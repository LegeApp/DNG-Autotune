//! Background workers: a thumbnail pool, one serial worker for viewer
//! previews, and a batch thread per encode job.
//!
//! Thumbnails are small independent decodes, so they run on a pool of
//! [`thumb_thread_count`] threads pulling from one shared queue, visible
//! tiles first ([`ThumbPool::prioritize`]). While a batch runs, the pool
//! keeps one *lane* (one decode at a time) so the browser stays responsive
//! without stealing the batch's cores; every batch worker that runs out of
//! files hands its share of lanes back ([`ThumbLanes`]).
//!
//! The batch runs on its own thread, so viewer previews never queue behind
//! it, and keeps [`batch_thread_count`] files in flight: while one file
//! sits in the encoder's serial phases, the next is already decoding. RAW
//! development is serialised process-wide by [`RAW_DEVELOP`] (raw-autotune
//! already fans out over every core, and two 50 MP develops at once would
//! double the peak memory), so overlap comes from decode-vs-encode, not
//! develop-vs-develop.
//!
//! Batch events are keyed by path, not by browser row, so the user can
//! browse other folders while a batch runs.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder, RgbImage};
use liminalkit_raster::Bitmap;

use crate::metadata::{self, Metadata};

/// RAW extensions routed to raw-autotune when autotune is on.
pub const RAW_EXTENSIONS: &[&str] = &[
    "arw", "cr2", "cr3", "nef", "nrw", "dng", "raf", "rw2", "rwl", "orf", "pef", "srw", "sr2",
    "kdc", "mdc", "mos", "iiq", "3fr", "fff", "erf", "mef", "raw",
];

/// Ordinary raster extensions decoded with the `image` crate.
pub const RASTER_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "tif", "tiff", "webp", "bmp", "gif", "qoi",
];

/// HEVC-based stills decoded with still265 (bpg-rs): HEIC/HEIF (phones,
/// `hif` from Canon/Fujifilm bodies) and BPG.
pub const HEVC_EXTENSIONS: &[&str] = &["heic", "heif", "hif", "bpg"];

/// Decodes larger than this are refused rather than risking an allocation
/// the machine cannot satisfy (a corrupt header can claim anything).
const MAX_DECODE_PIXELS: u64 = 200_000_000;

/// Browser tiles show 200px; a little headroom for HiDPI.
const THUMB_SIDE: u32 = 256;

/// The viewer zooms to 8x; 1920px stays crisp at 2x on a 1080p canvas
/// without costing much to downscale.
const PREVIEW_SIDE: u32 = 1920;

/// A JPEG `APP1` segment holds at most 65533 payload bytes, six of which
/// are the `Exif\0\0` marker.
const MAX_JPEG_EXIF: usize = 65_527;

/// Decoded 8-bit RGB pixels plus dimensions.
#[derive(Debug, Clone, Default)]
pub struct DecodedRgb {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl DecodedRgb {
    pub fn from_rgb_image(img: RgbImage) -> Self {
        let (width, height) = (img.width(), img.height());
        Self {
            width,
            height,
            data: img.into_raw(),
        }
    }

    fn is_consistent(&self) -> bool {
        self.data.len() == self.width as usize * self.height as usize * 3
    }

    /// The pixels as an `RgbImage`, or `self` back when the buffer does
    /// not match the dimensions.
    fn into_rgb_image(self) -> Result<RgbImage, Self> {
        if !self.is_consistent() {
            return Err(self);
        }
        // The length is checked, so `from_raw` cannot refuse.
        Ok(RgbImage::from_raw(self.width, self.height, self.data).unwrap_or_default())
    }
}

/// Upright pixels plus the metadata that travels with them. The pixels are
/// still in the source's colour space, described by `meta.icc`.
#[derive(Debug, Clone)]
pub struct Decoded {
    pub image: DecodedRgb,
    pub meta: Metadata,
}

/// Batch encode settings snapshotted when the job starts.
#[derive(Debug, Clone)]
pub struct EncodeConfig {
    pub jpeg_xl: bool,
    pub quality: f32,
    pub autotune: bool,
    /// Drop EXIF and XMP (capture details, GPS, camera serials). The ICC
    /// profile is colour, not privacy, so it is honoured either way.
    pub strip_metadata: bool,
}

/// One file of a batch and the folder its output goes to.
#[derive(Debug, Clone)]
pub struct BatchItem {
    pub path: PathBuf,
    pub output_dir: PathBuf,
}

/// Requests the UI can send to the preview worker thread.
#[derive(Debug)]
pub enum WorkerRequest {
    /// Decode a large preview (autotune applied when enabled).
    Preview {
        index: usize,
        path: PathBuf,
        autotune: bool,
    },
}

/// Events the workers send back to the UI thread.
#[derive(Debug)]
pub enum WorkerEvent {
    /// `path` lets the UI drop answers for a folder it has since left.
    ThumbDone {
        index: usize,
        path: PathBuf,
        image: Bitmap,
    },
    ThumbFailed {
        index: usize,
        path: PathBuf,
        message: String,
    },
    PreviewDone {
        index: usize,
        path: PathBuf,
        image: Bitmap,
    },
    PreviewFailed {
        index: usize,
        path: PathBuf,
        message: String,
    },
    /// A batch file entered the pipeline; several can be in flight at once.
    FileStarted {
        path: PathBuf,
    },
    FileDone {
        path: PathBuf,
        output: PathBuf,
        input_bytes: u64,
        output_bytes: u64,
    },
    FileError {
        path: PathBuf,
        message: String,
    },
    /// Every batch worker has joined. `cancelled` files never started.
    BatchFinished {
        cancelled: usize,
    },
    /// A folder checkbox's recursive scan finished (or was cut short).
    TreeScanned(TreeScan),
}

/// Thumbnail workers: one per core up to eight. JPEG/PNG decode plus a
/// downscale is fast, so more threads than that just contend on the bus.
pub fn thumb_thread_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
}

/// Files a batch keeps in flight at once: two, or three on hosts with more
/// than 16 threads. jpxl spends a large share of each encode in serial
/// phases, so a second file in flight roughly doubles throughput; a third
/// adds ~10% on a 20-thread host. Each extra file in flight adds ~1.8 GB of
/// peak memory on 10 MP photos, which is what keeps the count this low.
pub fn batch_thread_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .div_ceil(8)
        .clamp(2, 3)
}

/// Process-wide RAW develop gate: at most one raw-autotune develop runs at a
/// time (preview or batch). raw-autotune already parallelises one develop
/// across every core; a second concurrent develop would only add memory.
static RAW_DEVELOP: Mutex<()> = Mutex::new(());

fn extension_in(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| list.contains(&e.to_ascii_lowercase().as_str()))
}

pub fn is_raw(path: &Path) -> bool {
    extension_in(path, RAW_EXTENSIONS)
}

pub fn is_supported_image(path: &Path) -> bool {
    extension_in(path, RAW_EXTENSIONS)
        || extension_in(path, RASTER_EXTENSIONS)
        || extension_in(path, HEVC_EXTENSIONS)
}

/// JPEG companions from camera RAW+JPEG mode: a `.jpg`/`.jpeg` whose
/// directory and case-insensitive stem match a RAW file is suppressed — the
/// RAW develops better than the camera JPEG, so the JPEG is never encoded.
/// Pairing is deliberately directory-local and stem-based (mirroring
/// openarc), so an unrelated JPEG elsewhere is retained.
pub fn paired_raw_jpegs(paths: &[PathBuf]) -> BTreeSet<PathBuf> {
    let raw_keys: BTreeSet<(PathBuf, String)> = paths
        .iter()
        .filter(|path| is_raw(path))
        .filter_map(|path| pair_key(path))
        .collect();
    paths
        .iter()
        .filter(|path| is_pair_jpeg(path))
        .filter(|path| {
            pair_key(path)
                .as_ref()
                .is_some_and(|key| raw_keys.contains(key))
        })
        .cloned()
        .collect()
}

fn pair_key(path: &Path) -> Option<(PathBuf, String)> {
    Some((
        path.parent().unwrap_or_else(|| Path::new("")).to_path_buf(),
        path.file_stem()?.to_string_lossy().to_lowercase(),
    ))
}

fn is_pair_jpeg(path: &Path) -> bool {
    extension_in(path, &["jpg", "jpeg"])
}

// --- folder scanning --------------------------------------------------------------

/// Size and modification time from a folder listing: a cached tile is only
/// reused while the file it came from is unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
}

/// One folder's supported photos (sorted, with stamps), which of them are
/// RAW-paired camera JPEGs, and its subfolders.
#[derive(Debug, Default)]
pub struct FolderListing {
    pub photos: Vec<(PathBuf, FileStamp)>,
    pub paired: BTreeSet<PathBuf>,
    pub subfolders: Vec<PathBuf>,
}

impl FolderListing {
    /// The photos selecting this folder selects: all but the paired JPEGs.
    pub fn selectable(&self) -> Vec<PathBuf> {
        self.photos
            .iter()
            .map(|(path, _)| path)
            .filter(|path| !self.paired.contains(*path))
            .cloned()
            .collect()
    }
}

/// Hidden and system folders (`.git`, `$RECYCLE.BIN`) are never photo
/// folders worth walking into.
fn is_hidden_folder(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.') || name.starts_with('$'))
}

/// List `dir`: its supported photos and its visible subfolders. Linked
/// folders are not listed, so a recursive walk can never loop; linked
/// files are followed to what they point at.
pub fn list_folder(dir: &Path) -> FolderListing {
    let mut listing = FolderListing::default();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return listing;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if !is_hidden_folder(&path) {
                listing.subfolders.push(path);
            }
            continue;
        }
        if !is_supported_image(&path) {
            continue;
        }
        // The listing's own metadata is free on Windows.
        let meta = if kind.is_symlink() {
            std::fs::metadata(&path)
        } else {
            entry.metadata()
        };
        let Ok(meta) = meta else { continue };
        if !meta.is_file() {
            continue;
        }
        let stamp = FileStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        };
        listing.photos.push((path, stamp));
    }
    listing.photos.sort_by(|a, b| a.0.cmp(&b.0));
    listing.subfolders.sort();
    let paths: Vec<PathBuf> = listing
        .photos
        .iter()
        .map(|(path, _)| path.clone())
        .collect();
    listing.paired = paired_raw_jpegs(&paths);
    listing
}

/// A folder checkbox's recursive walk: what checking `root` selects.
#[derive(Debug, Default)]
pub struct TreeScan {
    pub root: PathBuf,
    /// Selectable photos of every folder in the tree that has any.
    pub folders: Vec<(PathBuf, Vec<PathBuf>)>,
    /// Selectable-photo total of each fully walked folder's whole subtree,
    /// so the sidebar can tell a fully selected folder from a partly
    /// selected one.
    pub totals: Vec<(PathBuf, usize)>,
    /// The walk hit a limit (or was cancelled) before finishing.
    pub truncated: bool,
}

/// Walk limits: checking a drive root must not stall forever or select a
/// million files by accident.
const MAX_TREE_FOLDERS: usize = 20_000;
const MAX_TREE_PHOTOS: usize = 200_000;
const MAX_TREE_DEPTH: usize = 32;

/// Walk `root` and every folder below it. `cancel` stops the walk early.
pub fn scan_tree(root: &Path, cancel: &AtomicBool) -> TreeScan {
    fn walk(
        dir: &Path,
        depth: usize,
        cancel: &AtomicBool,
        scan: &mut TreeScan,
        counts: &mut (usize, usize),
    ) -> usize {
        if cancel.load(Ordering::Relaxed)
            || counts.0 >= MAX_TREE_FOLDERS
            || counts.1 >= MAX_TREE_PHOTOS
        {
            scan.truncated = true;
            return 0;
        }
        counts.0 += 1;
        let listing = list_folder(dir);
        let selectable = listing.selectable();
        counts.1 += selectable.len();
        let mut total = selectable.len();
        if !selectable.is_empty() {
            scan.folders.push((dir.to_path_buf(), selectable));
        }
        if depth >= MAX_TREE_DEPTH && !listing.subfolders.is_empty() {
            scan.truncated = true;
        } else {
            for sub in &listing.subfolders {
                total += walk(sub, depth + 1, cancel, scan, counts);
            }
        }
        // A cut-short walk undercounts, so only complete subtrees say
        // how many photos they hold.
        if !scan.truncated {
            scan.totals.push((dir.to_path_buf(), total));
        }
        total
    }
    let mut scan = TreeScan {
        root: root.to_path_buf(),
        ..TreeScan::default()
    };
    walk(root, 0, cancel, &mut scan, &mut (0, 0));
    scan
}

/// Run [`scan_tree`] on its own thread; the result arrives as
/// [`WorkerEvent::TreeScanned`].
pub fn spawn_tree_scan(
    root: PathBuf,
    events: Sender<WorkerEvent>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("jxl-studio-scan".to_owned())
        .spawn(move || {
            let scan = scan_tree(&root, &cancel);
            let _ = events.send(WorkerEvent::TreeScanned(scan));
        })
        .map(drop)
        .map_err(|e| format!("cannot scan the folder: {e}"))
}

// --- decoding -------------------------------------------------------------------

/// Decode one file to full-resolution, upright RGB8 plus its metadata.
///
/// RAW files go through raw-autotune's deterministic automatic pipeline
/// (autotune on only); HEIC/HEIF and BPG through still265; everything else
/// through the `image` crate, with a mild automatic level stretch applied
/// when `autotune` is on.
pub fn decode_full(path: &Path, autotune: bool) -> Result<Decoded, String> {
    if is_raw(path) {
        if autotune {
            return develop_raw(path);
        }
        return Err("RAW files develop only with autotune on".to_owned());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read file: {e}"))?;
    let mut decoded = decode_bytes(&bytes)?;
    if autotune {
        auto_levels(&mut decoded.image.data);
    }
    Ok(decoded)
}

fn develop_raw(path: &Path) -> Result<Decoded, String> {
    let options = raw_autotune::api::RenderOptions::automatic();
    let rendered = {
        let _develop = RAW_DEVELOP.lock().unwrap_or_else(PoisonError::into_inner);
        raw_autotune::api::render_file(path, &options)
            .map_err(|e| format!("RAW develop failed: {e:#}"))?
    };
    if rendered.pixel_format != raw_autotune::api::PixelFormat::Rgb8Srgb {
        return Err("RAW develop returned an unexpected pixel format".to_owned());
    }
    let raw_autotune::api::RenderedImage {
        width,
        height,
        row_stride,
        data,
        exif,
        icc,
        ..
    } = rendered;
    let stride = width as usize * 3;
    let data = if row_stride == stride {
        data
    } else {
        // Compact strided rows into a tight RGB buffer.
        let mut tight = Vec::with_capacity(stride * height as usize);
        for row in data.chunks(row_stride.max(1)) {
            tight.extend_from_slice(&row[..stride.min(row.len())]);
        }
        tight
    };
    // raw-autotune builds the EXIF block itself from the RAW's metadata —
    // camera, lens, exposure, capture time and GPS — already sized to the
    // render and with orientation 1, because the pixels come out upright.
    let meta = Metadata {
        exif: exif.filter(|exif| metadata::is_tiff_blob(exif)),
        xmp: None,
        icc,
    };
    Ok(Decoded {
        image: DecodedRgb {
            width,
            height,
            data,
        },
        meta,
    })
}

/// Decode any non-RAW file from memory, picking the decoder by content.
fn decode_bytes(bytes: &[u8]) -> Result<Decoded, String> {
    if metadata::is_bpg(bytes) {
        decode_bpg(bytes)
    } else if metadata::is_heif(bytes) {
        decode_heif(bytes)
    } else {
        decode_raster(bytes)
    }
}

fn check_pixels(width: u64, height: u64) -> Result<(), String> {
    if width == 0 || height == 0 || width.saturating_mul(height) > MAX_DECODE_PIXELS {
        return Err(format!("unsupported image size {width}×{height}"));
    }
    Ok(())
}

fn decode_raster(bytes: &[u8]) -> Result<Decoded, String> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("could not read image: {e}"))?;
    let format = reader.format();
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("could not decode image: {e}"))?;
    // Metadata first: the decoder is consumed by the pixel decode.
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut meta = Metadata {
        exif: decoder.exif_metadata().ok().flatten(),
        xmp: decoder.xmp_metadata().ok().flatten(),
        icc: decoder.icc_profile().ok().flatten(),
    };
    // The TIFF decoder exposes no EXIF block; rebuild one from the IFDs.
    if meta.exif.is_none() && format == Some(image::ImageFormat::Tiff) {
        meta.exif = metadata::exif_from_tiff(bytes);
    }
    let mut dynamic =
        DynamicImage::from_decoder(decoder).map_err(|e| format!("could not decode image: {e}"))?;
    let rotated = orientation != Orientation::NoTransforms;
    dynamic.apply_orientation(orientation);
    // `into_rgb8` reuses the buffer when the file is already RGB8 (JPEG).
    let image = DecodedRgb::from_rgb_image(dynamic.into_rgb8());
    meta.normalize(image.width, image.height, rotated);
    Ok(Decoded { image, meta })
}

fn decoded_from_output(output: still265::DecodeOutput) -> Result<DecodedRgb, String> {
    let image = DecodedRgb {
        width: output.width,
        height: output.height,
        data: output.data,
    };
    if !image.is_consistent() {
        return Err("decoder returned a truncated image".to_owned());
    }
    Ok(image)
}

fn decode_heif(bytes: &[u8]) -> Result<Decoded, String> {
    let info =
        still265::get_heic_image_info(bytes).map_err(|e| format!("could not read HEIC: {e}"))?;
    check_pixels(u64::from(info.width), u64::from(info.height))?;
    let output = still265::decode_heic(bytes, still265::PixelLayout::Rgb8)
        .map_err(|e| format!("HEIC decode failed: {e}"))?;
    let image = decoded_from_output(output)?;
    let mut meta = metadata::heif_metadata(bytes);
    // still265 applies the container's rotation and mirror properties, so
    // the pixels are already upright whatever the EXIF says.
    meta.normalize(image.width, image.height, true);
    Ok(Decoded { image, meta })
}

fn decode_bpg(bytes: &[u8]) -> Result<Decoded, String> {
    let info =
        still265::ImageInfo::from_bytes(bytes).map_err(|e| format!("could not read BPG: {e}"))?;
    check_pixels(u64::from(info.width), u64::from(info.height))?;
    let limits = still265::Limits {
        max_pixels: Some(MAX_DECODE_PIXELS),
        ..Default::default()
    };
    let output = still265::DecoderConfig::new()
        .decode_request(bytes)
        .with_output_layout(still265::PixelLayout::Rgb8)
        .with_limits(&limits)
        .decode()
        .map_err(|e| format!("BPG decode failed: {e}"))?;
    let image = decoded_from_output(output)?;
    let mut meta = metadata::bpg_metadata(bytes);
    // BPG has no orientation field: bpgenc keeps the camera's EXIF
    // orientation beside unrotated pixels, so honour it here.
    let orientation = meta.exif.as_deref().map_or(1, metadata::exif_orientation);
    let image = orient(image, orientation);
    meta.normalize(image.width, image.height, orientation != 1);
    Ok(Decoded { image, meta })
}

/// Turn pixels upright for an EXIF orientation (1..=8).
fn orient(image: DecodedRgb, orientation: u8) -> DecodedRgb {
    let Some(orientation) =
        Orientation::from_exif(orientation).filter(|o| *o != Orientation::NoTransforms)
    else {
        return image;
    };
    match image.into_rgb_image() {
        Ok(rgb) => {
            let mut dynamic = DynamicImage::ImageRgb8(rgb);
            dynamic.apply_orientation(orientation);
            DecodedRgb::from_rgb_image(dynamic.into_rgb8())
        }
        Err(image) => image,
    }
}

/// Decode a JPEG with DCT-domain downscaling to at least `side` pixels on
/// its longer edge — 1/8 of the IDCT work for a thumbnail — and turn it
/// upright. `orientation` overrides the JPEG's own EXIF (a RAW preview
/// takes its orientation from the RAW container). The pixels stay in the
/// file's colour space; only its ICC profile comes along, because these
/// images are painted on screen, never encoded.
fn jpeg_scaled(jpeg: &[u8], side: u32, orientation: Option<u8>) -> Result<Decoded, String> {
    let mut decoder = jpeg_decoder::Decoder::new(jpeg);
    decoder
        .read_info()
        .map_err(|e| format!("could not read JPEG: {e}"))?;
    let info = decoder.info().ok_or("could not read JPEG header")?;
    let (w, h) = (u32::from(info.width), u32::from(info.height));
    check_pixels(u64::from(w), u64::from(h))?;
    let longest = w.max(h);
    if longest > side {
        let request_w = (w * side / longest).max(1) as u16;
        let request_h = (h * side / longest).max(1) as u16;
        decoder
            .scale(request_w, request_h)
            .map_err(|e| format!("could not scale JPEG: {e}"))?;
    }
    let pixels = decoder
        .decode()
        .map_err(|e| format!("could not decode JPEG: {e}"))?;
    let info = decoder.info().ok_or("could not read JPEG header")?;
    let data = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => pixels,
        jpeg_decoder::PixelFormat::L8 => pixels.iter().flat_map(|&v| [v, v, v]).collect(),
        // CMYK and 16-bit JPEGs go to the general decoder instead.
        _ => return Err("unsupported JPEG pixel format".to_owned()),
    };
    let image = DecodedRgb {
        width: u32::from(info.width),
        height: u32::from(info.height),
        data,
    };
    if !image.is_consistent() {
        return Err("JPEG decoded to a truncated image".to_owned());
    }
    let orientation =
        orientation.unwrap_or_else(|| decoder.exif_data().map_or(1, metadata::exif_orientation));
    Ok(Decoded {
        image: orient(image, orientation),
        meta: Metadata {
            icc: decoder.icc_profile(),
            ..Metadata::default()
        },
    })
}

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF])
}

fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("cannot read file: {e}"))
}

/// Decode for display at about `side` pixels: a JPEG at reduced DCT scale,
/// anything else (CMYK and 12-bit JPEGs included) in full.
fn decode_scaled(bytes: &[u8], side: u32) -> Result<Decoded, String> {
    match is_jpeg(bytes).then(|| jpeg_scaled(bytes, side, None)) {
        Some(Ok(decoded)) => Ok(decoded),
        _ => decode_bytes(bytes),
    }
}

/// A RAW file's embedded camera preview at about `side` pixels, upright.
fn raw_preview(raw: &[u8], side: u32) -> Result<Decoded, String> {
    let jpeg =
        metadata::raw_preview_jpeg(raw).ok_or_else(|| "RAW — no embedded preview".to_owned())?;
    jpeg_scaled(jpeg, side, metadata::raw_orientation(raw))
}

/// RAW thumbnails read this much of the file first: cameras put their
/// previews near the start, so most RAW tiles never read the sensor data.
const RAW_PREFIX_BYTES: u64 = 16 * 1024 * 1024;

/// A RAW tile from the file's prefix, or from the whole file when the
/// prefix holds nothing tile-sized (or cuts the preview off).
fn raw_thumbnail(path: &Path) -> Result<Decoded, String> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(RAW_PREFIX_BYTES).read_to_end(&mut head))
        .map_err(|e| format!("cannot read file: {e}"))?;
    let whole_file = (head.len() as u64) < RAW_PREFIX_BYTES;
    match raw_preview(&head, THUMB_SIDE) {
        Ok(decoded)
            if whole_file || decoded.image.width.max(decoded.image.height) >= THUMB_SIDE =>
        {
            Ok(decoded)
        }
        Err(e) if whole_file => Err(e),
        _ => raw_preview(&read_file(path)?, THUMB_SIDE),
    }
}

/// How a downscale resamples.
#[derive(Debug, Clone, Copy)]
enum Resample {
    /// Area sampling: about 3x cheaper than `Smooth` on a large image, and
    /// indistinguishable at tile size.
    Area,
    /// Triangle filter, for the viewer.
    Smooth,
}

/// The last steps for anything painted on screen: shrink to `side`,
/// auto-level when asked (on the small image — the histogram is sampled,
/// so it levels like the full one), and convert to sRGB.
fn for_display(decoded: Decoded, side: u32, resample: Resample, levels: bool) -> DecodedRgb {
    let mut image = fit_within(decoded.image, side, resample);
    if levels {
        auto_levels(&mut image.data);
    }
    if let Some(icc) = &decoded.meta.icc {
        metadata::convert_to_srgb(&mut image.data, icc);
    }
    image
}

/// A browser tile: upright, sRGB, at most [`THUMB_SIDE`] on its long edge.
///
/// JPEGs (and RAW files, through the camera's embedded JPEG preview) decode
/// at reduced DCT scale; everything else decodes in full and downscales.
/// Thumbnails never run the (slow) RAW developer.
pub fn thumbnail(path: &Path) -> Result<DecodedRgb, String> {
    let decoded = if is_raw(path) {
        raw_thumbnail(path)?
    } else {
        decode_scaled(&read_file(path)?, THUMB_SIDE)?
    };
    Ok(for_display(decoded, THUMB_SIDE, Resample::Area, false))
}

/// A viewer image: upright, sRGB, at most [`PREVIEW_SIDE`] on its long edge.
pub fn preview(path: &Path, autotune: bool) -> Result<DecodedRgb, String> {
    let raw = is_raw(path);
    let decoded = match (raw, autotune) {
        (true, true) => decode_full(path, true)?,
        // Without the developer, show what the camera embedded.
        (true, false) => raw_preview(&read_file(path)?, PREVIEW_SIDE)
            .map_err(|_| "no embedded preview — enable autotune to develop this RAW".to_owned())?,
        (false, _) => decode_scaled(&read_file(path)?, PREVIEW_SIDE)?,
    };
    Ok(for_display(
        decoded,
        PREVIEW_SIDE,
        Resample::Smooth,
        autotune && !raw,
    ))
}

/// Mild deterministic auto-levels for already-developed raster images.
///
/// Per-channel percentile stretch (p1..p99 mapped to 0..255). RAW files never
/// reach this: they are developed by raw-autotune instead.
fn auto_levels(rgb: &mut [u8]) {
    if rgb.len() < 3 {
        return;
    }
    // Sample every 16th pixel so 50 MP images stay cheap. A histogram gives
    // the same order statistics as sorting the samples, in one pass.
    let mut hist = [[0u32; 256]; 3];
    let mut count = 0usize;
    for px in rgb.chunks_exact(3).step_by(16) {
        hist[0][px[0] as usize] += 1;
        hist[1][px[1] as usize] += 1;
        hist[2][px[2] as usize] += 1;
        count += 1;
    }
    let mut maps: [[u8; 256]; 3] = [[0; 256]; 3];
    for (c, hist) in hist.iter().enumerate() {
        let lo = nth_sample(hist, count / 100).max(1) as f32;
        let hi = nth_sample(hist, count * 99 / 100).max(1) as f32;
        for (v, slot) in maps[c].iter_mut().enumerate() {
            let stretched = if hi > lo {
                (v as f32 - lo) * 255.0 / (hi - lo)
            } else {
                v as f32
            };
            *slot = stretched.round().clamp(0.0, 255.0) as u8;
        }
    }
    for px in rgb.chunks_exact_mut(3) {
        px[0] = maps[0][px[0] as usize];
        px[1] = maps[1][px[1] as usize];
        px[2] = maps[2][px[2] as usize];
    }
}

/// The `k`th smallest sample (0-based) of a 256-bin histogram.
fn nth_sample(hist: &[u32; 256], k: usize) -> u8 {
    let mut seen = 0usize;
    for (value, &n) in hist.iter().enumerate() {
        seen += n as usize;
        if seen > k {
            return value as u8;
        }
    }
    u8::MAX
}

/// Target size for fitting `w`×`h` within `max_side`, preserving aspect
/// ratio; `None` when it already fits.
fn fit_dims(w: u32, h: u32, max_side: u32) -> Option<(u32, u32)> {
    let longest = w.max(h);
    if longest <= max_side || longest == 0 {
        return None;
    }
    let scale = max_side as f32 / longest as f32;
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    Some((nw, nh))
}

/// Downscale to fit within `max_side`, preserving aspect ratio. Takes
/// ownership so an image that already fits moves through uncopied.
fn fit_within(decoded: DecodedRgb, max_side: u32, resample: Resample) -> DecodedRgb {
    let Some((w, h)) = fit_dims(decoded.width, decoded.height, max_side) else {
        return decoded;
    };
    match decoded.into_rgb_image() {
        Ok(img) => DecodedRgb::from_rgb_image(match resample {
            Resample::Area => image::imageops::thumbnail(&img, w, h),
            Resample::Smooth => {
                image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle)
            }
        }),
        Err(decoded) => decoded,
    }
}

/// RGB8 worker pixels → an opaque [`Bitmap`] for `Painter::blit`. Done on
/// the worker threads so the UI thread only swaps the result in.
pub fn bitmap_from_decoded(decoded: &DecodedRgb) -> Bitmap {
    let pixels = decoded
        .data
        .chunks_exact(3)
        .map(|px| {
            0xff00_0000 | (u32::from(px[0]) << 16) | (u32::from(px[1]) << 8) | u32::from(px[2])
        })
        .collect();
    Bitmap {
        width: decoded.width,
        height: decoded.height,
        pixels,
    }
}

// --- encoding -------------------------------------------------------------------

/// Encode one decoded image into `output_dir`. Returns the output path and
/// its size in bytes.
///
/// Unless `strip_metadata` is set, the source's EXIF travels in an `Exif`
/// box (JPEG-XL) or `APP1` segment (JPEG), and its XMP in an `xml ` box or
/// XMP `APP1`; the output file also inherits the source's modification
/// time, so photo managers that sort by file date keep their order.
pub fn encode_one(
    decoded: Decoded,
    source: &Path,
    config: &EncodeConfig,
    output_dir: &Path,
) -> Result<(PathBuf, u64), String> {
    let Decoded { mut image, meta } = decoded;
    let keep = !config.strip_metadata;
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let (extension, bytes) = if config.jpeg_xl {
        // JPEG-XL output is signalled as sRGB (the lossy path accepts
        // nothing else), so pixels in another colour space — Display P3
        // phone photos, Adobe RGB camera JPEGs — are converted rather than
        // mis-tagged.
        if let Some(icc) = &meta.icc {
            metadata::convert_to_srgb(&mut image.data, icc);
        }
        // jpxl quality is a SSIMULACRA2 minimum score (0..100, 100 routes to
        // lossless). Refusals surface per-file via the normal error path.
        let mut encoder = jpxl::Encoder::new()
            .with_container(true)
            .with_quality(f64::from(config.quality))
            .map_err(|e| format!("JXL quality rejected: {e}"))?;
        if keep && let Some(exif) = meta.exif.as_ref().filter(|e| metadata::is_tiff_blob(e)) {
            encoder = encoder
                .with_exif(exif.clone())
                .map_err(|e| format!("JXL metadata rejected: {e}"))?;
        }
        let mut encoded = encoder
            .encode_rgb8(image.width, image.height, &image.data)
            .map_err(|e| format!("JXL encode failed: {e}"))?;
        if keep && let Some(xmp) = &meta.xmp {
            metadata::append_jxl_xmp(&mut encoded, xmp);
        }
        ("jxl", encoded)
    } else {
        let quality = config.quality.clamp(1.0, 100.0).round() as u8;
        let mut buf = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        // The pixels stay in the source colour space, so its profile always
        // travels: stripping metadata must never shift colours.
        if let Some(icc) = &meta.icc {
            let _ = encoder.set_icc_profile(icc.clone());
        }
        if keep && let Some(exif) = meta.exif.as_ref().filter(|e| e.len() <= MAX_JPEG_EXIF) {
            let _ = encoder.set_exif_metadata(exif.clone());
        }
        encoder
            .write_image(
                &image.data,
                image.width,
                image.height,
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("JPEG encode failed: {e}"))?;
        if keep && let Some(xmp) = &meta.xmp {
            metadata::insert_jpeg_xmp(&mut buf, xmp);
        }
        ("jpg", buf)
    };
    std::fs::create_dir_all(output_dir).map_err(|e| format!("cannot create output dir: {e}"))?;
    // Two sources can share a stem (`photo.png` beside `photo.jpg`), and a
    // re-run meets its own output: never silently overwrite, suffix instead.
    // `create_new` claims the name atomically, so concurrent batch workers
    // encoding same-stem siblings can never pick the same file.
    let mut n = 1u32;
    let (output, mut file) = loop {
        let name = if n == 1 {
            format!("{stem}.{extension}")
        } else {
            format!("{stem}-{n}.{extension}")
        };
        let candidate = output_dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(format!("cannot write output: {e}")),
        }
    };
    if let Err(e) = std::io::Write::write_all(&mut file, &bytes) {
        drop(file);
        let _ = std::fs::remove_file(&output);
        return Err(format!("cannot write output: {e}"));
    }
    if keep && let Ok(modified) = std::fs::metadata(source).and_then(|m| m.modified()) {
        let _ = file.set_modified(modified);
    }
    Ok((output, bytes.len() as u64))
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "decoder panicked".to_owned())
}

/// Run one file's work, turning a decoder panic into an error for that file
/// alone — never a dead batch, pool thread or viewer.
fn guarded<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(work))
        .unwrap_or_else(|panic| Err(format!("decoder crashed: {}", panic_message(&*panic))))
}

/// Decode and encode one batch file: `(output, input bytes, output bytes)`.
fn process_item(item: &BatchItem, config: &EncodeConfig) -> Result<(PathBuf, u64, u64), String> {
    let input_bytes = std::fs::metadata(&item.path).map_or(0, |m| m.len());
    let decoded = decode_full(&item.path, config.autotune)?;
    let (output, output_bytes) = encode_one(decoded, &item.path, config, &item.output_dir)?;
    Ok((output, input_bytes, output_bytes))
}

/// Run one batch: up to [`batch_thread_count`] workers pull files from a
/// shared cursor, each decoding then encoding its file, so one file's
/// decode overlaps another's encode. The calling thread is one of the
/// workers, so the batch always progresses even if no extra thread spawns.
/// Per-file events arrive in completion order; [`WorkerEvent::BatchFinished`]
/// follows once every worker has joined. `cancel` stops workers from
/// starting new files; files already in flight finish.
fn run_batch(
    items: &[BatchItem],
    config: &EncodeConfig,
    events: &Sender<WorkerEvent>,
    cancel: &AtomicBool,
    lanes: Option<&ThumbLanes>,
) {
    let next = AtomicUsize::new(0);
    let workers = batch_thread_count().min(items.len()).max(1);
    // Thumbnails keep one lane while the batch owns the CPU, so browsing
    // stays responsive; each worker that runs dry hands its share back.
    if let Some(lanes) = lanes {
        lanes.restrict(1);
    }
    let work = |events: &Sender<WorkerEvent>| {
        while !cancel.load(Ordering::Relaxed) {
            let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) else {
                break;
            };
            let _ = events.send(WorkerEvent::FileStarted {
                path: item.path.clone(),
            });
            let event = match guarded(|| process_item(item, config)) {
                Ok((output, input_bytes, output_bytes)) => WorkerEvent::FileDone {
                    path: item.path.clone(),
                    output,
                    input_bytes,
                    output_bytes,
                },
                Err(message) => WorkerEvent::FileError {
                    path: item.path.clone(),
                    message,
                },
            };
            let _ = events.send(event);
        }
        if let Some(lanes) = lanes {
            lanes.release_share(workers);
        }
    };
    std::thread::scope(|scope| {
        for n in 1..workers {
            let events = events.clone();
            let work = &work;
            // A worker that fails to spawn just leaves the batch narrower.
            let _ = std::thread::Builder::new()
                .name(format!("jxl-studio-batch-{n}"))
                .spawn_scoped(scope, move || work(&events));
        }
        work(events);
    });
    let started = next.load(Ordering::Relaxed).min(items.len());
    if let Some(lanes) = lanes {
        lanes.restore();
    }
    let _ = events.send(WorkerEvent::BatchFinished {
        cancelled: items.len() - started,
    });
}

/// Start a batch on its own thread. Events go to `events` (the shared
/// worker channel); `cancel` stops it between files; `lanes`, when given,
/// throttles the thumbnail pool while it runs.
pub fn spawn_batch(
    items: Vec<BatchItem>,
    config: EncodeConfig,
    events: Sender<WorkerEvent>,
    cancel: Arc<AtomicBool>,
    lanes: Option<ThumbLanes>,
) -> Result<JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name("jxl-studio-batch".to_owned())
        .spawn(move || run_batch(&items, &config, &events, &cancel, lanes.as_ref()))
        .map_err(|e| format!("cannot start the batch: {e}"))
}

// --- thumbnail pool ---------------------------------------------------------------

/// One queued thumbnail decode; `index` refers to the browser row.
#[derive(Debug)]
struct ThumbJob {
    index: usize,
    path: PathBuf,
}

struct ThumbQueue {
    jobs: VecDeque<ThumbJob>,
    /// Pool threads that exist.
    threads: usize,
    /// How many of them may decode at once (a batch narrows this).
    lanes: usize,
    /// Decodes running right now.
    active: usize,
    closed: bool,
}

struct ThumbShared {
    queue: Mutex<ThumbQueue>,
    wake: Condvar,
}

impl ThumbShared {
    fn lock(&self) -> MutexGuard<'_, ThumbQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_lanes(&self, lanes: impl FnOnce(&ThumbQueue) -> usize) {
        let mut queue = self.lock();
        queue.lanes = lanes(&queue).clamp(1, queue.threads.max(1));
        drop(queue);
        self.wake.notify_all();
    }
}

/// The thumbnail pool's queue. Every pool thread pulls from it, so a slow
/// file never strands work queued behind it on a busy thread. Answers
/// arrive as [`WorkerEvent::ThumbDone`] / [`WorkerEvent::ThumbFailed`] on
/// the shared event channel, in whatever order the threads finish.
/// Dropping the pool lets its threads finish the queue and exit.
pub struct ThumbPool {
    shared: Arc<ThumbShared>,
}

impl ThumbPool {
    /// Queue thumbnail decodes at the back, under one lock.
    pub fn request_all(&self, jobs: impl IntoIterator<Item = (usize, PathBuf)>) {
        let mut queue = self.shared.lock();
        if queue.threads == 0 {
            return;
        }
        queue.jobs.extend(
            jobs.into_iter()
                .map(|(index, path)| ThumbJob { index, path }),
        );
        drop(queue);
        self.shared.wake.notify_all();
    }

    /// Queue one thumbnail decode at the back.
    #[cfg(test)]
    pub fn request(&self, index: usize, path: PathBuf) {
        self.request_all([(index, path)]);
    }

    /// Drop every job still queued (a folder switch makes them stale).
    /// Decodes already running finish and still report; their events carry
    /// the path so the UI can tell them from the new folder's rows.
    pub fn clear(&self) {
        self.shared.lock().jobs.clear();
    }

    /// Move the queued jobs for `paths` (the tiles on screen) to the front,
    /// keeping their relative order, so the visible tiles fill in first.
    pub fn prioritize(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let wanted: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let mut queue = self.shared.lock();
        if queue.jobs.is_empty() {
            return;
        }
        let (mut front, back): (VecDeque<ThumbJob>, VecDeque<ThumbJob>) = queue
            .jobs
            .drain(..)
            .partition(|job| wanted.contains(job.path.as_path()));
        front.extend(back);
        queue.jobs = front;
    }

    /// Jobs still waiting for a thread.
    pub fn queued(&self) -> usize {
        self.shared.lock().jobs.len()
    }

    /// A handle a batch uses to narrow and widen the pool.
    pub fn lanes(&self) -> ThumbLanes {
        ThumbLanes {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for ThumbPool {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.wake.notify_all();
    }
}

/// Lets a batch decide how many thumbnail decodes may run beside it.
#[derive(Clone)]
pub struct ThumbLanes {
    shared: Arc<ThumbShared>,
}

impl ThumbLanes {
    /// Allow at most `lanes` concurrent decodes (never fewer than one).
    pub fn restrict(&self, lanes: usize) {
        self.shared.set_lanes(|_| lanes);
    }

    /// A batch worker ran out of files: give the pool its share of the
    /// threads back (`threads / batch_workers`, rounded up).
    pub fn release_share(&self, batch_workers: usize) {
        self.shared
            .set_lanes(|queue| queue.lanes + queue.threads.div_ceil(batch_workers.max(1)));
    }

    /// Back to every pool thread decoding.
    pub fn restore(&self) {
        self.shared.set_lanes(|queue| queue.threads);
    }
}

/// Decode one thumbnail on a pool thread.
fn handle_thumb_job(job: ThumbJob, events: &Sender<WorkerEvent>) {
    let ThumbJob { index, path } = job;
    let event = match guarded(|| thumbnail(&path)) {
        Ok(image) => WorkerEvent::ThumbDone {
            index,
            image: bitmap_from_decoded(&image),
            path,
        },
        Err(message) => WorkerEvent::ThumbFailed {
            index,
            message,
            path,
        },
    };
    let _ = events.send(event);
}

/// Spawn the thumbnail pool: `threads` decoders sharing one job queue and
/// one event channel. Returns the pool's queue and the thread handles.
pub fn spawn_thumb_pool(
    events: Sender<WorkerEvent>,
    threads: usize,
) -> (ThumbPool, Vec<JoinHandle<()>>) {
    let shared = Arc::new(ThumbShared {
        queue: Mutex::new(ThumbQueue {
            jobs: VecDeque::new(),
            threads: 0,
            lanes: 0,
            active: 0,
            closed: false,
        }),
        wake: Condvar::new(),
    });
    let mut handles = Vec::new();
    for n in 0..threads.max(1) {
        let events = events.clone();
        let shared = Arc::clone(&shared);
        // A pool thread that fails to spawn is skipped, not fatal: the pool
        // just runs smaller, and thumbnails still arrive.
        let Ok(handle) = std::thread::Builder::new()
            .name(format!("jxl-studio-thumb-{n}"))
            .spawn(move || thumb_thread(&shared, &events))
        else {
            continue;
        };
        handles.push(handle);
    }
    {
        let mut queue = shared.lock();
        queue.threads = handles.len();
        queue.lanes = handles.len();
    }
    shared.wake.notify_all();
    (ThumbPool { shared }, handles)
}

fn thumb_thread(shared: &ThumbShared, events: &Sender<WorkerEvent>) {
    loop {
        let job = {
            let mut queue = shared.lock();
            loop {
                if queue.active < queue.lanes
                    && let Some(job) = queue.jobs.pop_front()
                {
                    queue.active += 1;
                    break job;
                }
                if queue.closed && queue.jobs.is_empty() {
                    return;
                }
                queue = shared
                    .wake
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        // The lock is held only for the dequeue, never the decode.
        handle_thumb_job(job, events);
        shared.lock().active -= 1;
        shared.wake.notify_one();
    }
}

// --- preview worker ---------------------------------------------------------------

fn handle_request(request: WorkerRequest, events: &Sender<WorkerEvent>) {
    let WorkerRequest::Preview {
        index,
        path,
        autotune,
    } = request;
    let event = match guarded(|| preview(&path, autotune)) {
        Ok(image) => WorkerEvent::PreviewDone {
            index,
            image: bitmap_from_decoded(&image),
            path,
        },
        Err(message) => WorkerEvent::PreviewFailed {
            index,
            message,
            path,
        },
    };
    let _ = events.send(event);
}

/// Spawn the preview worker thread. Returns the request sender, the event
/// receiver, a spare event sender (for the thumbnail pool and batches,
/// which share the event channel), and the thread handle (joined when the
/// app exits by dropping the sender).
pub fn spawn_worker() -> (
    Sender<WorkerRequest>,
    Receiver<WorkerEvent>,
    Sender<WorkerEvent>,
    JoinHandle<()>,
) {
    let (request_tx, request_rx) = channel::<WorkerRequest>();
    let (event_tx, event_rx) = channel::<WorkerEvent>();
    let pool_tx = event_tx.clone();
    let handle = std::thread::Builder::new()
        .name("jxl-studio-worker".to_owned())
        .spawn(move || {
            while let Ok(mut request) = request_rx.recv() {
                // A newer preview supersedes the queued ones: stepping
                // quickly through the viewer must not develop every photo
                // it passed on the way.
                while let Ok(newer) = request_rx.try_recv() {
                    request = newer;
                }
                handle_request(request, &event_tx);
            }
        })
        .expect("failed to spawn worker thread");
    (request_tx, event_rx, pool_tx, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_png(dir: &Path, name: &str) -> PathBuf {
        let mut img = RgbImage::new(64, 48);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([(x * 4) as u8, (y * 5) as u8, 128]);
        }
        let path = dir.join(name);
        img.save(&path).expect("fixture must save");
        path
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "jxl-batch-studio-test-{}-{}",
            std::process::id(),
            tag
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir must exist");
        dir
    }

    fn config(jpeg_xl: bool, quality: f32, autotune: bool) -> EncodeConfig {
        EncodeConfig {
            jpeg_xl,
            quality,
            autotune,
            strip_metadata: false,
        }
    }

    /// A minimal big-endian EXIF block: IFD0 {Make "Cam", Orientation 6}.
    fn exif_rotated() -> Vec<u8> {
        let mut out = vec![0x4D, 0x4D, 0x00, 0x2A, 0, 0, 0, 8];
        out.extend_from_slice(&2u16.to_be_bytes());
        out.extend_from_slice(&0x010Fu16.to_be_bytes());
        out.extend_from_slice(&2u16.to_be_bytes());
        out.extend_from_slice(&4u32.to_be_bytes());
        out.extend_from_slice(b"Cam\0");
        out.extend_from_slice(&0x0112u16.to_be_bytes());
        out.extend_from_slice(&3u16.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&[0, 6, 0, 0]);
        out.extend_from_slice(&0u32.to_be_bytes());
        out
    }

    #[test]
    fn raw_jpeg_pairs_suppress_only_the_directory_local_jpeg() {
        // Mirrors openarc's pairing rule: directory-local, case-insensitive
        // stem match, only `jpg`/`jpeg` suppressed.
        let discovered = vec![
            PathBuf::from("roll/IMG_0001.JPG"),
            PathBuf::from("roll/img_0001.cr3"),
            PathBuf::from("roll/IMG_0002.jpeg"),
            PathBuf::from("other/IMG_0001.jpg"),
            PathBuf::from("other/IMG_0003.NEF"),
        ];
        let suppressed = paired_raw_jpegs(&discovered);
        assert_eq!(
            suppressed,
            BTreeSet::from([PathBuf::from("roll/IMG_0001.JPG")])
        );
    }

    #[test]
    fn pairing_leaves_non_jpeg_rasters_and_unpaired_files_alone() {
        let discovered = vec![
            PathBuf::from("roll/scan.tif"),
            PathBuf::from("roll/scan.cr2"),
            PathBuf::from("roll/solo.png"),
            PathBuf::from("roll/solo.jpg"),
        ];
        assert!(paired_raw_jpegs(&discovered).is_empty());
    }

    #[test]
    fn heic_and_bpg_files_are_listed() {
        assert!(is_supported_image(Path::new("a/IMG_0001.HEIC")));
        assert!(is_supported_image(Path::new("a/shot.hif")));
        assert!(is_supported_image(Path::new("a/photo.bpg")));
        assert!(!is_supported_image(Path::new("a/notes.txt")));
    }

    #[test]
    fn the_thumbnail_pool_answers_every_job() {
        use std::time::Duration;
        let dir = scratch_dir("thumb-pool");
        let mut paths = Vec::new();
        for i in 0..12 {
            paths.push(synthetic_png(&dir, &format!("img_{i:02}.png")));
        }
        paths.push(dir.join("missing.png"));
        let (event_tx, event_rx) = channel::<WorkerEvent>();
        let pool = spawn_thumb_pool(event_tx, 4).0;
        for (index, path) in paths.iter().enumerate() {
            pool.request(index, path.clone());
        }
        pool.prioritize(&paths[10..]);
        drop(pool);
        let mut done = 0;
        let mut failed = 0;
        while let Ok(event) = event_rx.recv_timeout(Duration::from_secs(30)) {
            match event {
                WorkerEvent::ThumbDone { image, .. } => {
                    assert_eq!((image.width, image.height), (64, 48));
                    done += 1;
                }
                WorkerEvent::ThumbFailed { .. } => failed += 1,
                _ => {}
            }
            if done + failed == paths.len() {
                break;
            }
        }
        assert_eq!((done, failed), (12, 1));
    }

    #[test]
    fn a_restricted_pool_still_answers_and_restores() {
        use std::time::Duration;
        let dir = scratch_dir("thumb-lanes");
        let paths: Vec<PathBuf> = (0..6)
            .map(|i| synthetic_png(&dir, &format!("lane_{i}.png")))
            .collect();
        let (event_tx, event_rx) = channel::<WorkerEvent>();
        let pool = spawn_thumb_pool(event_tx, 4).0;
        let lanes = pool.lanes();
        lanes.restrict(1);
        for (index, path) in paths.iter().enumerate() {
            pool.request(index, path.clone());
        }
        let mut answered = 0;
        while answered < paths.len() {
            match event_rx.recv_timeout(Duration::from_secs(30)) {
                Ok(WorkerEvent::ThumbDone { .. } | WorkerEvent::ThumbFailed { .. }) => {
                    answered += 1;
                }
                Ok(_) => {}
                Err(_) => panic!("a one-lane pool must still drain its queue"),
            }
        }
        lanes.restore();
        assert_eq!(pool.queued(), 0);
    }

    #[test]
    fn the_pool_size_stays_within_reason() {
        assert!((2..=8).contains(&thumb_thread_count()));
    }

    #[test]
    fn decode_and_fit_round_trip() {
        let dir = scratch_dir("decode");
        let src = synthetic_png(&dir, "src.png");
        let full = decode_full(&src, true).expect("raster must decode");
        assert_eq!((full.image.width, full.image.height), (64, 48));
        let small = fit_within(full.image, 32, Resample::Smooth);
        assert_eq!((small.width, small.height), (32, 24));
    }

    #[test]
    fn qoi_files_decode() {
        // `qoi` is in RASTER_EXTENSIONS, so the `image` dependency must carry
        // the matching feature or .qoi files list but never decode.
        let dir = scratch_dir("qoi");
        let img = RgbImage::from_fn(16, 16, |x, y| {
            image::Rgb([(x * 16) as u8, (y * 16) as u8, 128])
        });
        let path = dir.join("src.qoi");
        img.save(&path).expect("qoi fixture must save");
        assert!(is_supported_image(&path));
        let full = decode_full(&path, false).expect("qoi must decode");
        assert_eq!((full.image.width, full.image.height), (16, 16));
    }

    /// A 64x48 JPEG carrying EXIF orientation 6 (rotate 90° clockwise).
    fn rotated_jpeg(dir: &Path) -> PathBuf {
        let img = RgbImage::from_fn(64, 48, |x, _| image::Rgb([(x * 4) as u8, 0, 0]));
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90);
        encoder.set_exif_metadata(exif_rotated()).expect("exif");
        encoder
            .write_image(img.as_raw(), 64, 48, image::ExtendedColorType::Rgb8)
            .expect("jpeg");
        let path = dir.join("rotated.jpg");
        std::fs::write(&path, bytes).expect("write");
        path
    }

    #[test]
    fn exif_orientation_turns_the_pixels_and_resets_the_tag() {
        let dir = scratch_dir("orient");
        let src = rotated_jpeg(&dir);
        let full = decode_full(&src, false).expect("jpeg must decode");
        assert_eq!((full.image.width, full.image.height), (48, 64));
        let exif = full.meta.exif.expect("exif must survive the decode");
        assert_eq!(metadata::exif_orientation(&exif), 1);
        // The thumbnail and viewer paths agree with the batch.
        let thumb = thumbnail(&src).expect("thumbnail");
        assert_eq!((thumb.width, thumb.height), (48, 64));
    }

    #[test]
    fn jxl_output_carries_the_source_exif_unless_stripped() {
        let dir = scratch_dir("jxl-exif");
        let src = rotated_jpeg(&dir);
        let out = dir.join("out");
        let full = decode_full(&src, false).expect("decode");
        let (kept, _) =
            encode_one(full.clone(), &src, &config(true, 60.0, false), &out).expect("encode");
        let bytes = std::fs::read(&kept).expect("read");
        assert!(memchr::memmem::find(&bytes, b"Exif").is_some());
        let stripped_config = EncodeConfig {
            strip_metadata: true,
            ..config(true, 60.0, false)
        };
        let (stripped, _) = encode_one(full, &src, &stripped_config, &out).expect("encode");
        let bytes = std::fs::read(&stripped).expect("read");
        assert!(memchr::memmem::find(&bytes, b"Exif").is_none());
    }

    #[test]
    fn jpeg_batch_encode_writes_file() {
        let dir = scratch_dir("jpeg");
        let src = synthetic_png(&dir, "src.png");
        let full = decode_full(&src, true).expect("raster must decode");
        let (output, size) = encode_one(full, &src, &config(false, 60.0, true), &dir.join("out"))
            .expect("jpeg must encode");
        assert_eq!(output.extension().and_then(|e| e.to_str()), Some("jpg"));
        assert!(output.is_file());
        assert_eq!(std::fs::metadata(&output).expect("stat").len(), size);
        assert!(size > 100);
    }

    #[test]
    fn an_existing_output_gets_a_suffix_instead_of_an_overwrite() {
        let dir = scratch_dir("dedupe");
        let src = synthetic_png(&dir, "src.png");
        let full = decode_full(&src, true).expect("raster must decode");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let cfg = config(false, 80.0, false);
        let (first, _) = encode_one(full.clone(), &src, &cfg, &out).expect("first must encode");
        assert_eq!(first.file_name().and_then(|n| n.to_str()), Some("src.jpg"));
        // A same-stem sibling (`src.jpg` beside `src.png`) and a re-run both
        // meet the existing file.
        let (second, _) = encode_one(full, &src, &cfg, &out).expect("second must encode");
        assert_eq!(
            second.file_name().and_then(|n| n.to_str()),
            Some("src-2.jpg")
        );
        assert_ne!(
            std::fs::read(&first).expect("read"),
            Vec::<u8>::new(),
            "the first output must survive"
        );
    }

    #[test]
    fn the_worker_answers_preview_requests() {
        use std::time::Duration;
        let dir = scratch_dir("worker-requests");
        let src = synthetic_png(&dir, "src.png");
        let missing = dir.join("missing.png");
        let (tx, rx, _pool_tx, handle) = spawn_worker();
        tx.send(WorkerRequest::Preview {
            index: 1,
            path: src.clone(),
            autotune: true,
        })
        .expect("send");
        let mut previews = 0;
        let mut failures = 0;
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(30)) {
            match event {
                WorkerEvent::PreviewDone { image, .. } => {
                    assert_eq!((image.width, image.height), (64, 48));
                    assert!(!image.pixels.is_empty());
                    previews += 1;
                    break;
                }
                WorkerEvent::PreviewFailed { .. } => failures += 1,
                _ => {}
            }
        }
        // Sent after the first answered, so it is never superseded.
        tx.send(WorkerRequest::Preview {
            index: 2,
            path: missing,
            autotune: true,
        })
        .expect("send");
        drop(tx);
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(30)) {
            if let WorkerEvent::PreviewFailed { index, .. } = event {
                assert_eq!(index, 2);
                failures += 1;
                break;
            }
        }
        assert_eq!((previews, failures), (1, 1));
        handle.join().expect("worker joins");
    }

    fn run_to_finish(
        items: Vec<BatchItem>,
        config: EncodeConfig,
    ) -> (Vec<WorkerEvent>, JoinHandle<()>) {
        use std::time::Duration;
        let (tx, rx) = channel::<WorkerEvent>();
        let handle =
            spawn_batch(items, config, tx, Arc::new(AtomicBool::new(false)), None).expect("spawn");
        let mut events = Vec::new();
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(60)) {
            let finished = matches!(event, WorkerEvent::BatchFinished { .. });
            events.push(event);
            if finished {
                break;
            }
        }
        (events, handle)
    }

    #[test]
    fn a_batch_reports_per_file_results_and_sizes() {
        let dir = scratch_dir("worker-batch");
        let good = synthetic_png(&dir, "good.png");
        let missing = dir.join("missing.png");
        let out = dir.join("out");
        let items = vec![
            BatchItem {
                path: good,
                output_dir: out.clone(),
            },
            BatchItem {
                path: missing,
                output_dir: out,
            },
        ];
        let (events, handle) = run_to_finish(items, config(false, 80.0, false));
        let mut done = 0;
        let mut errors = 0;
        for event in &events {
            match event {
                WorkerEvent::FileDone {
                    input_bytes,
                    output_bytes,
                    ..
                } => {
                    assert!(*input_bytes > 0 && *output_bytes > 0);
                    done += 1;
                }
                WorkerEvent::FileError { .. } => errors += 1,
                _ => {}
            }
        }
        assert!(
            matches!(
                events.last(),
                Some(WorkerEvent::BatchFinished { cancelled: 0 })
            ),
            "the batch must terminate"
        );
        assert_eq!((done, errors), (1, 1));
        handle.join().expect("batch joins");
    }

    #[test]
    fn a_cancelled_batch_starts_nothing_new() {
        let dir = scratch_dir("worker-cancel");
        let items: Vec<BatchItem> = (0..4)
            .map(|i| BatchItem {
                path: synthetic_png(&dir, &format!("c{i}.png")),
                output_dir: dir.join("out"),
            })
            .collect();
        let (tx, rx) = channel::<WorkerEvent>();
        let handle = spawn_batch(
            items,
            config(false, 80.0, false),
            tx,
            Arc::new(AtomicBool::new(true)),
            None,
        )
        .expect("spawn");
        let finished = rx
            .iter()
            .find(|e| matches!(e, WorkerEvent::BatchFinished { .. }));
        assert!(matches!(
            finished,
            Some(WorkerEvent::BatchFinished { cancelled: 4 })
        ));
        handle.join().expect("batch joins");
    }

    #[test]
    fn a_parallel_batch_never_lets_same_stem_sources_share_an_output() {
        // Eight `shot.png` sources in sibling folders all claim `shot.jpg`
        // while several batch workers run: each must land in its own file.
        let dir = scratch_dir("worker-batch-stems");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let items: Vec<BatchItem> = (0..8)
            .map(|i| {
                let sub = dir.join(format!("roll{i}"));
                std::fs::create_dir_all(&sub).expect("sub dir");
                BatchItem {
                    path: synthetic_png(&sub, "shot.png"),
                    output_dir: out.clone(),
                }
            })
            .collect();
        let (events, handle) = run_to_finish(items, config(false, 80.0, false));
        let mut started = BTreeSet::new();
        let mut outputs = BTreeSet::new();
        for event in events {
            match event {
                WorkerEvent::FileStarted { path } => {
                    started.insert(path);
                }
                WorkerEvent::FileDone { path, output, .. } => {
                    assert!(started.contains(&path), "done before started");
                    assert!(outputs.insert(output), "two files share an output");
                }
                WorkerEvent::FileError { message, .. } => panic!("encode failed: {message}"),
                _ => {}
            }
        }
        assert_eq!(started.len(), 8);
        assert_eq!(outputs.len(), 8);
        let on_disk = std::fs::read_dir(&out).expect("out dir").count();
        assert_eq!(on_disk, 8, "every output must survive on disk");
        handle.join().expect("batch joins");
    }

    #[test]
    fn jxl_batch_encode_writes_file() {
        let dir = scratch_dir("jxl");
        let src = synthetic_png(&dir, "src.png");
        let full = decode_full(&src, true).expect("raster must decode");
        let (output, _) = encode_one(full, &src, &config(true, 60.0, true), &dir.join("out"))
            .expect("jxl must encode");
        assert_eq!(output.extension().and_then(|e| e.to_str()), Some("jxl"));
        assert!(output.is_file());
        assert!(std::fs::metadata(&output).expect("stat").len() > 100);
        // Round-trip: the batch output must decode in an independent decoder.
        let bytes = std::fs::read(&output).expect("read back");
        let image = jxl_oxide::JxlImage::read_with_defaults(bytes.as_slice())
            .expect("jxl-oxide must parse batch output");
        assert_eq!((image.width(), image.height()), (64, 48));
        image.render_frame(0).expect("frame must render");
    }
}
