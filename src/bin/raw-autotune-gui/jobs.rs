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
//! it. Non-RAW files keep [`batch_thread_count`] in flight: while one file
//! sits in the encoder's serial phases, the next is already decoding. They
//! are decoded at their own depth, channels and colour space by
//! [`crate::source`] (HEIC/HEIF and BPG through still265), and JPEG XL and
//! AVIF files are copied unchanged. RAW
//! files then go through [`raw_autotune::run_jobs`] — the same batch the
//! command line runs, with its memory-planned concurrency, noise pooling and
//! summary, and the advanced options applied — so a RAW developed here is
//! the RAW the CLI would write for the same flags. Viewer develops are
//! serialised among themselves by [`RAW_DEVELOP`].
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
use image::{DynamicImage, ImageDecoder, RgbImage};
use liminalkit_raster::Bitmap;

use raw_autotune::batch::{BatchEvent, CancelToken};
use raw_autotune::{InputJob, OutputFormat, RenderOptions, RunOptions};

use crate::metadata::{self, Metadata};
use crate::source::{self, Disposition};

/// Ordinary raster extensions decoded with the `image` crate.
pub const RASTER_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "tif", "tiff", "webp", "bmp", "gif", "qoi",
];

/// HEVC-based stills decoded with still265: HEIC/HEIF (phones, `hif` from
/// Canon/Fujifilm bodies) and BPG. Decoding only: nothing here encodes either.
pub const HEVC_EXTENSIONS: &[&str] = &["heic", "heif", "hif", "bpg"];

/// Browser tiles show 200px; a little headroom for HiDPI.
const THUMB_SIDE: u32 = 256;

/// The viewer zooms to 8x; 1920px stays crisp at 2x on a 1080p canvas
/// without costing much to downscale.
const PREVIEW_SIDE: u32 = 1920;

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
    pub format: OutputFormat,
    /// JPEG XL: minimum SSIMULACRA2 score (100 = lossless). JPEG: quality.
    /// TIFF and PNG ignore it.
    pub quality: f32,
    /// Auto-levels for non-RAW sources. RAW files always develop.
    pub autotune: bool,
    /// Drop EXIF and XMP (capture details, GPS, camera serials). The ICC
    /// profile is colour, not privacy, so it is honoured either way.
    pub strip_metadata: bool,
    /// Everything RAW development uses: the advanced options, with the
    /// format, quality and metadata choices above already applied.
    pub raw: Arc<RunOptions>,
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
    /// Decode a large preview (autotune applied when enabled). A RAW
    /// develops with `render` (the current advanced options), or the
    /// automatic profile when `None`.
    Preview {
        index: usize,
        path: PathBuf,
        autotune: bool,
        render: Option<Arc<RenderOptions>>,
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
        /// Why the output is not a plain encode, when it is not: see
        /// [`ItemDone::note`].
        note: Option<String>,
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

/// A RAW the developer can decode: the library's own list (Rawler's), so
/// the browser, the "RAW files only" filter and the batch agree with the
/// command line about what counts.
pub fn is_raw(path: &Path) -> bool {
    raw_autotune::is_supported_raw(path)
}

/// Everything the browser lists: RAW files, rasters the `image` crate
/// decodes, HEVC stills, and JPEG XL and AVIF files, which a batch copies
/// unchanged ([`source::is_passthrough`]).
pub fn is_supported_image(path: &Path) -> bool {
    is_raw(path)
        || extension_in(path, RASTER_EXTENSIONS)
        || extension_in(path, HEVC_EXTENSIONS)
        || source::is_passthrough(path)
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
/// files are followed to what they point at. `raw_only` lists RAW files and
/// nothing else.
pub fn list_folder(dir: &Path, raw_only: bool) -> FolderListing {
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
        if !is_supported_image(&path) || (raw_only && !is_raw(&path)) {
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

/// Walk `root` and every folder below it. `cancel` stops the walk early;
/// `raw_only` counts and selects RAW files only.
pub fn scan_tree(root: &Path, cancel: &AtomicBool, raw_only: bool) -> TreeScan {
    fn walk(
        dir: &Path,
        depth: usize,
        cancel: &AtomicBool,
        raw_only: bool,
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
        let listing = list_folder(dir, raw_only);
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
                total += walk(sub, depth + 1, cancel, raw_only, scan, counts);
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
    walk(root, 0, cancel, raw_only, &mut scan, &mut (0, 0));
    scan
}

/// Run [`scan_tree`] on its own thread; the result arrives as
/// [`WorkerEvent::TreeScanned`].
pub fn spawn_tree_scan(
    root: PathBuf,
    events: Sender<WorkerEvent>,
    cancel: Arc<AtomicBool>,
    raw_only: bool,
) -> Result<(), String> {
    std::thread::Builder::new()
        .name("raw-autotune-scan".to_owned())
        .spawn(move || {
            let scan = scan_tree(&root, &cancel, raw_only);
            let _ = events.send(WorkerEvent::TreeScanned(scan));
        })
        .map(drop)
        .map_err(|e| format!("cannot scan the folder: {e}"))
}

// --- decoding -------------------------------------------------------------------

/// Decode one file to full-resolution, upright RGB8 plus its metadata.
///
/// RAW files go through raw-autotune's deterministic automatic pipeline;
/// HEIC/HEIF and BPG through still265; everything else through the `image`
/// crate, with a mild automatic level stretch applied when `autotune` is on.
/// This is the display path: a batch
/// encodes non-RAW files through [`source::load`], which narrows nothing.
#[cfg(test)]
pub fn decode_full(path: &Path, autotune: bool) -> Result<Decoded, String> {
    decode_full_with(path, autotune, None)
}

/// [`decode_full`], developing a RAW with `render` instead of the automatic
/// profile.
pub fn decode_full_with(
    path: &Path,
    autotune: bool,
    render: Option<&RenderOptions>,
) -> Result<Decoded, String> {
    if is_raw(path) {
        return develop_raw(path, render);
    }
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read file: {e}"))?;
    let mut decoded = decode_bytes(&bytes)?;
    if autotune {
        auto_levels(&mut decoded.image.data);
    }
    Ok(decoded)
}

fn develop_raw(path: &Path, render: Option<&RenderOptions>) -> Result<Decoded, String> {
    let mut options = render.cloned().unwrap_or_else(RenderOptions::automatic);
    options.pixel_format = raw_autotune::api::PixelFormat::Rgb8Srgb;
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

/// Decode any non-RAW file from memory to RGB8, picking the decoder by
/// content.
fn decode_bytes(bytes: &[u8]) -> Result<Decoded, String> {
    if metadata::is_bpg(bytes) {
        decode_bpg(bytes)
    } else if metadata::is_heif(bytes) {
        decode_heif(bytes)
    } else {
        decode_raster(bytes)
    }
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

/// Decodes larger than this are refused rather than risking an allocation
/// the machine cannot satisfy (a corrupt header can claim anything).
const MAX_DECODE_PIXELS: u64 = 200_000_000;

fn check_pixels(width: u64, height: u64) -> Result<(), String> {
    if width == 0 || height == 0 || width.saturating_mul(height) > MAX_DECODE_PIXELS {
        return Err(format!("unsupported image size {width}×{height}"));
    }
    Ok(())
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

/// JPEG XL and AVIF files are listed and copied, but nothing here decodes
/// them, so they have no tile or preview; say so instead of reporting a
/// decode failure.
fn no_preview_for_passthrough(path: &Path) -> Result<(), String> {
    match source::passthrough_kind(path) {
        Some(kind) => Err(format!("{kind} — copied unchanged, no preview")),
        None => Ok(()),
    }
}

/// A browser tile: upright, sRGB, at most [`THUMB_SIDE`] on its long edge.
///
/// JPEGs (and RAW files, through the camera's embedded JPEG preview) decode
/// at reduced DCT scale; everything else decodes in full and downscales.
/// Thumbnails never run the (slow) RAW developer.
pub fn thumbnail(path: &Path) -> Result<DecodedRgb, String> {
    no_preview_for_passthrough(path)?;
    let decoded = if is_raw(path) {
        raw_thumbnail(path)?
    } else {
        decode_scaled(&read_file(path)?, THUMB_SIDE)?
    };
    Ok(for_display(decoded, THUMB_SIDE, Resample::Area, false))
}

/// A viewer image: upright, sRGB, at most [`PREVIEW_SIDE`] on its long edge.
/// A RAW develops with `render`, or the automatic profile when `None`.
pub fn preview_with(
    path: &Path,
    autotune: bool,
    render: Option<&RenderOptions>,
) -> Result<DecodedRgb, String> {
    no_preview_for_passthrough(path)?;
    let raw = is_raw(path);
    let decoded = match (raw, autotune) {
        (true, true) => decode_full_with(path, true, render)?,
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

/// One finished batch file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemDone {
    pub output: PathBuf,
    pub input_bytes: u64,
    pub output_bytes: u64,
    /// Anything the user did not ask for but should know: the original was
    /// copied instead of encoded, or the encode was forced lossless.
    pub note: Option<String>,
}

/// Write encoded `bytes` for `source` into `output_dir`. Returns the output
/// path. The output inherits the source's modification time when
/// `keep_mtime` is set, so photo managers that sort by file date keep their
/// order.
fn write_output(
    source: &Path,
    output_dir: &Path,
    extension: &str,
    bytes: &[u8],
    keep_mtime: bool,
) -> Result<PathBuf, String> {
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let (output, mut file) = claim_output(output_dir, stem, extension)?;
    if let Err(e) = std::io::Write::write_all(&mut file, bytes) {
        drop(file);
        let _ = std::fs::remove_file(&output);
        return Err(format!("cannot write output: {e}"));
    }
    if keep_mtime && let Ok(modified) = std::fs::metadata(source).and_then(|m| m.modified()) {
        let _ = file.set_modified(modified);
    }
    Ok(output)
}

/// Whether two folders are the same place on disk.
fn same_folder(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Copy `item`'s file into its output folder byte for byte, under its own
/// name and modification time: the outcome for JPEG XL and AVIF files and
/// for sources the chosen output cannot carry. `reason` ends the sentence
/// "copied unchanged: …".
///
/// A byte copy carries the file's metadata with it, so it is refused when
/// the job strips metadata: leaving a file out is recoverable, publishing a
/// location that was meant to be removed is not.
fn keep_original(
    item: &BatchItem,
    config: &EncodeConfig,
    input_bytes: u64,
    reason: &str,
) -> Result<ItemDone, String> {
    if config.strip_metadata {
        return Err(format!(
            "not copied: {reason}, and an unchanged copy would keep the metadata this job strips"
        ));
    }
    let source_dir = item.path.parent().unwrap_or_else(|| Path::new(""));
    if same_folder(source_dir, &item.output_dir) {
        return Ok(ItemDone {
            output: item.path.clone(),
            input_bytes,
            output_bytes: input_bytes,
            note: Some(format!("left in place: {reason}")),
        });
    }
    let stem = item
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let extension = item
        .path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin");
    let (output, mut file) = claim_output(&item.output_dir, stem, extension)?;
    let copied = std::fs::File::open(&item.path)
        .and_then(|mut source| std::io::copy(&mut source, &mut file));
    let output_bytes = match copied {
        Ok(bytes) => bytes,
        Err(e) => {
            drop(file);
            let _ = std::fs::remove_file(&output);
            return Err(format!("cannot copy the original: {e}"));
        }
    };
    if let Ok(modified) = std::fs::metadata(&item.path).and_then(|m| m.modified()) {
        let _ = file.set_modified(modified);
    }
    Ok(ItemDone {
        output,
        input_bytes,
        output_bytes,
        note: Some(format!("copied unchanged: {reason}")),
    })
}

/// Claim `<stem>.<extension>` in `output_dir`, or `<stem>-2`, `-3`… when
/// taken. Two sources can share a stem (`photo.png` beside `photo.jpg`), and
/// a re-run meets its own output: never silently overwrite, suffix instead.
/// `create_new` claims the name atomically, so concurrent batch workers
/// encoding same-stem siblings can never pick the same file.
fn claim_output(
    output_dir: &Path,
    stem: &str,
    extension: &str,
) -> Result<(PathBuf, std::fs::File), String> {
    std::fs::create_dir_all(output_dir).map_err(|e| format!("cannot create output dir: {e}"))?;
    let mut n = 1u32;
    loop {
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
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(format!("cannot write output: {e}")),
        }
    }
}

/// The source's modification time onto `output`, so photo managers that
/// sort by file date keep their order.
fn inherit_mtime(source: &Path, output: &Path) {
    if let (Ok(modified), Ok(file)) = (
        std::fs::metadata(source).and_then(|m| m.modified()),
        std::fs::OpenOptions::new().write(true).open(output),
    ) {
        let _ = file.set_modified(modified);
    }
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

/// Decode and encode one non-RAW batch file.
///
/// A JPEG XL or AVIF file is copied unchanged without being read as an
/// image. Anything else is decoded at its own depth, channels and colour
/// space and encoded without narrowing any of them; where the chosen output
/// cannot carry the source, the original is copied instead. Unless
/// `strip_metadata` is set, the source's EXIF travels in an `Exif` box (JPEG
/// XL) or `APP1` segment (JPEG), its XMP in an `xml ` box or XMP `APP1`, and
/// the output inherits the source's modification time.
pub fn process_item(item: &BatchItem, config: &EncodeConfig) -> Result<ItemDone, String> {
    let input_bytes = std::fs::metadata(&item.path).map_or(0, |m| m.len());
    if let Some(kind) = source::passthrough_kind(&item.path) {
        let reason = format!("{kind} is already compressed");
        return keep_original(item, config, input_bytes, &reason);
    }
    let mut decoded = source::load(&read_file(&item.path)?)?;
    if config.autotune {
        source::auto_levels(&mut decoded.samples);
    }
    let request = source::EncodeRequest {
        format: config.format,
        quality: config.quality,
        keep_metadata: !config.strip_metadata,
        jxl: &config.raw.jxl,
    };
    match source::encode(decoded, &request)? {
        Disposition::Encoded {
            extension,
            bytes,
            note,
        } => {
            let output = write_output(
                &item.path,
                &item.output_dir,
                extension,
                &bytes,
                !config.strip_metadata,
            )?;
            Ok(ItemDone {
                output,
                input_bytes,
                output_bytes: bytes.len() as u64,
                note,
            })
        }
        Disposition::KeepOriginal(reason) => keep_original(item, config, input_bytes, &reason),
    }
}

/// Run one batch: non-RAW files first, then RAW files.
///
/// Non-RAW: up to [`batch_thread_count`] workers pull files from a shared
/// cursor, each decoding then encoding its file, so one file's decode
/// overlaps another's encode. The calling thread is one of the workers, so
/// the batch always progresses even if no extra thread spawns.
///
/// RAW: [`run_raw_batch`] hands them to the library's batch.
///
/// Per-file events arrive in completion order; [`WorkerEvent::BatchFinished`]
/// follows once everything has joined. `cancel` stops new files from
/// starting; files already in flight finish.
fn run_batch(
    items: &[BatchItem],
    config: &EncodeConfig,
    events: &Sender<WorkerEvent>,
    cancel: &Arc<AtomicBool>,
    lanes: Option<&ThumbLanes>,
) {
    let (raw_items, other_items): (Vec<&BatchItem>, Vec<&BatchItem>) =
        items.iter().partition(|item| is_raw(&item.path));
    let next = AtomicUsize::new(0);
    let workers = batch_thread_count().min(other_items.len()).max(1);
    // Thumbnails keep one lane while the batch owns the CPU, so browsing
    // stays responsive; each worker that runs dry hands its share back
    // (once the RAW part, which uses every core, is done).
    if let Some(lanes) = lanes {
        lanes.restrict(1);
    }
    let release = raw_items.is_empty();
    let work = |events: &Sender<WorkerEvent>| {
        while !cancel.load(Ordering::Relaxed) {
            let Some(item) = other_items.get(next.fetch_add(1, Ordering::Relaxed)) else {
                break;
            };
            let _ = events.send(WorkerEvent::FileStarted {
                path: item.path.clone(),
            });
            let event = match guarded(|| process_item(item, config)) {
                Ok(done) => WorkerEvent::FileDone {
                    path: item.path.clone(),
                    output: done.output,
                    input_bytes: done.input_bytes,
                    output_bytes: done.output_bytes,
                    note: done.note,
                },
                Err(message) => WorkerEvent::FileError {
                    path: item.path.clone(),
                    message,
                },
            };
            let _ = events.send(event);
        }
        if release && let Some(lanes) = lanes {
            lanes.release_share(workers);
        }
    };
    if !other_items.is_empty() {
        std::thread::scope(|scope| {
            for n in 1..workers {
                let events = events.clone();
                let work = &work;
                // A worker that fails to spawn just leaves the batch narrower.
                let _ = std::thread::Builder::new()
                    .name(format!("raw-autotune-batch-{n}"))
                    .spawn_scoped(scope, move || work(&events));
            }
            work(events);
        });
    }
    let started = next.load(Ordering::Relaxed).min(other_items.len());
    let mut cancelled = other_items.len() - started;
    cancelled += run_raw_batch(&raw_items, config, events, cancel);
    if let Some(lanes) = lanes {
        lanes.restore();
    }
    let _ = events.send(WorkerEvent::BatchFinished { cancelled });
}

/// Develop the RAW files of a batch through [`raw_autotune::run_jobs`].
/// Returns how many were never started because the batch was cancelled.
///
/// Output names are claimed up front exactly as for other files (`stem.ext`,
/// suffixed when taken), then the library writes into them; a file that
/// fails or never starts has its claim removed again.
fn run_raw_batch(
    items: &[&BatchItem],
    config: &EncodeConfig,
    events: &Sender<WorkerEvent>,
    cancel: &Arc<AtomicBool>,
) -> usize {
    if items.is_empty() {
        return 0;
    }
    if cancel.load(Ordering::Relaxed) {
        return items.len();
    }
    let extension = config.format.extension();
    let mut jobs = Vec::with_capacity(items.len());
    let mut claims: Vec<Option<PathBuf>> = Vec::with_capacity(items.len());
    for item in items {
        let stem = item
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("image");
        match claim_output(&item.output_dir, stem, extension) {
            Ok((output, file)) => {
                drop(file);
                jobs.push(InputJob::with_output(&item.path, &output));
                claims.push(Some(output));
            }
            Err(message) => {
                let _ = events.send(WorkerEvent::FileError {
                    path: item.path.clone(),
                    message,
                });
                claims.push(None);
            }
        }
    }
    // `jobs` holds only the claimed items, in order; map back by input path.
    let claimed: HashSet<PathBuf> = jobs.iter().map(|job| job.input.clone()).collect();
    if claimed.is_empty() {
        return 0;
    }
    let keep_mtime = !config.strip_metadata;
    let cancelled = AtomicUsize::new(0);
    let on_event = |event: BatchEvent<'_>| match event {
        BatchEvent::FileStarted { input, .. } => {
            let _ = events.send(WorkerEvent::FileStarted {
                path: input.to_path_buf(),
            });
        }
        BatchEvent::FileFinished { input, result, .. } => {
            let event = match result {
                Ok(report) => {
                    let output = report.output.clone().unwrap_or_default();
                    if keep_mtime {
                        inherit_mtime(input, &output);
                    }
                    WorkerEvent::FileDone {
                        path: input.to_path_buf(),
                        input_bytes: std::fs::metadata(input).map_or(0, |m| m.len()),
                        output_bytes: std::fs::metadata(&output).map_or(0, |m| m.len()),
                        output,
                        note: None,
                    }
                }
                Err(error) => WorkerEvent::FileError {
                    path: input.to_path_buf(),
                    message: format!("{error:#}"),
                },
            };
            let _ = events.send(event);
        }
        BatchEvent::FileCancelled { .. } => {
            cancelled.fetch_add(1, Ordering::Relaxed);
        }
        _ => {}
    };
    let outcome = raw_autotune::run_jobs(
        jobs,
        &config.raw,
        &on_event,
        &CancelToken::from_flag(Arc::clone(cancel)),
    );
    // Remove the claims of files that produced nothing: failed, cancelled,
    // or the whole batch refused (bad options).
    for claim in claims.iter().flatten() {
        if std::fs::metadata(claim).is_ok_and(|m| m.len() == 0) {
            let _ = std::fs::remove_file(claim);
        }
    }
    if let Err(error) = outcome {
        let message = format!("{error:#}");
        for path in claimed {
            let _ = events.send(WorkerEvent::FileError {
                path,
                message: message.clone(),
            });
        }
        return 0;
    }
    cancelled.into_inner()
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
        .name("raw-autotune-batch".to_owned())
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
            .name(format!("raw-autotune-thumb-{n}"))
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
        render,
    } = request;
    let event = match guarded(|| preview_with(&path, autotune, render.as_deref())) {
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
        .name("raw-autotune-worker".to_owned())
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
    use image::ImageEncoder;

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
            "raw-autotune-gui-test-{}-{}",
            std::process::id(),
            tag
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir must exist");
        dir
    }

    fn config(jpeg_xl: bool, quality: f32, autotune: bool) -> EncodeConfig {
        EncodeConfig {
            format: if jpeg_xl {
                OutputFormat::Jxl
            } else {
                OutputFormat::Jpeg
            },
            quality,
            autotune,
            strip_metadata: false,
            raw: Arc::new(RunOptions::default()),
        }
    }

    /// One file through the batch path, as a batch worker runs it.
    fn encode(source: &Path, config: &EncodeConfig, output_dir: &Path) -> ItemDone {
        let item = BatchItem {
            path: source.to_path_buf(),
            output_dir: output_dir.to_path_buf(),
        };
        process_item(&item, config).expect("the file must encode")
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
    fn heic_and_bpg_files_are_listed_for_decoding() {
        for name in ["a/IMG_0001.HEIC", "a/shot.hif", "a/photo.bpg"] {
            let path = Path::new(name);
            assert!(is_supported_image(path), "{name} must be listed");
            assert!(
                !source::is_passthrough(path),
                "{name} is decoded, not copied"
            );
        }
    }

    #[test]
    fn jxl_and_avif_files_are_listed_for_passthrough() {
        for name in ["a/x.jxl", "a/y.AVIF"] {
            let path = Path::new(name);
            assert!(is_supported_image(path), "{name} must be listed");
            assert!(
                source::is_passthrough(path),
                "{name} must be copied, not decoded"
            );
            let error = thumbnail(path).expect_err("nothing decodes a passthrough file");
            assert!(error.contains("copied unchanged"), "{error}");
        }
        assert!(!is_supported_image(Path::new("a/notes.txt")));
        assert!(!source::is_passthrough(Path::new("a/photo.jpg")));
    }

    /// A file that is no image at all under a passthrough name: if anything
    /// tried to decode it, the test would fail on the decode.
    fn opaque_file(dir: &Path, name: &str) -> (PathBuf, Vec<u8>) {
        let bytes: Vec<u8> = (0..4_099u32).map(|i| (i * 31 % 251) as u8).collect();
        let path = dir.join(name);
        std::fs::write(&path, &bytes).expect("fixture must write");
        (path, bytes)
    }

    #[test]
    fn passthrough_copies_jxl_and_avif_byte_for_byte() {
        let dir = scratch_dir("passthrough-copy");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        for (name, kind) in [("a.jxl", "JPEG XL"), ("b.AVIF", "AVIF")] {
            let (path, bytes) = opaque_file(&dir, name);
            let stamp =
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(stamp))
                .expect("fixture mtime");
            // Whatever the output format, the file is copied, not re-encoded.
            for jpeg_xl in [true, false] {
                let done = encode(&path, &config(jpeg_xl, 60.0, true), &out);
                assert_eq!(std::fs::read(&done.output).expect("read"), bytes, "{name}");
                assert_eq!(done.output_bytes, bytes.len() as u64);
                assert_eq!(
                    done.output.extension(),
                    path.extension(),
                    "{name} keeps its name"
                );
                let note = done.note.expect("a copy says it is a copy");
                assert!(
                    note.starts_with("copied unchanged") && note.contains(kind),
                    "{note}"
                );
                assert_eq!(
                    std::fs::metadata(&done.output)
                        .and_then(|m| m.modified())
                        .expect("mtime"),
                    stamp
                );
            }
            assert_eq!(
                std::fs::read(&path).expect("source"),
                bytes,
                "the source is untouched"
            );
        }
    }

    #[test]
    fn passthrough_never_overwrites_and_leaves_a_file_in_its_own_folder_alone() {
        let dir = scratch_dir("passthrough-names");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let (path, bytes) = opaque_file(&dir, "shot.jxl");
        let first = encode(&path, &config(true, 60.0, false), &out);
        let second = encode(&path, &config(true, 60.0, false), &out);
        assert_eq!(
            first.output.file_name().and_then(|n| n.to_str()),
            Some("shot.jxl")
        );
        assert_eq!(
            second.output.file_name().and_then(|n| n.to_str()),
            Some("shot-2.jxl")
        );
        // Output folder == source folder: no `shot-2.jxl` beside the source.
        let in_place = encode(&path, &config(true, 60.0, false), &dir);
        assert_eq!(in_place.output, path);
        assert!(
            in_place
                .note
                .is_some_and(|note| note.starts_with("left in place"))
        );
        assert!(!dir.join("shot-2.jxl").exists());
        assert_eq!(std::fs::read(&path).expect("source"), bytes);
    }

    #[test]
    fn passthrough_is_refused_when_the_job_strips_metadata() {
        let dir = scratch_dir("passthrough-strip");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let (path, _) = opaque_file(&dir, "gps.avif");
        let item = BatchItem {
            path,
            output_dir: out.clone(),
        };
        let stripping = EncodeConfig {
            strip_metadata: true,
            ..config(true, 60.0, false)
        };
        let error = process_item(&item, &stripping).expect_err("a copy would keep the metadata");
        assert!(error.contains("metadata"), "{error}");
        assert!(!out.join("gps.avif").exists(), "nothing may be written");
    }

    #[test]
    fn passthrough_keeps_the_original_when_the_output_cannot_carry_the_source() {
        // A PNG whose transparency is in use, sent to JPEG: the original
        // goes to the output whole rather than losing its alpha.
        let dir = scratch_dir("passthrough-alpha");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let image = image::RgbaImage::from_fn(24, 24, |x, y| {
            image::Rgba([x as u8, y as u8, 9, if x < 12 { 255 } else { 40 }])
        });
        let path = dir.join("logo.png");
        image.save(&path).expect("fixture must save");
        let bytes = std::fs::read(&path).expect("read");
        let done = encode(&path, &config(false, 90.0, false), &out);
        assert_eq!(
            done.output.file_name().and_then(|n| n.to_str()),
            Some("logo.png")
        );
        assert_eq!(std::fs::read(&done.output).expect("read"), bytes);
        assert!(done.note.is_some_and(|note| note.contains("transparency")));
        // The same file to JPEG XL is encoded, with its alpha.
        let done = encode(&path, &config(true, 60.0, false), &out);
        assert_eq!(
            done.output.extension().and_then(|e| e.to_str()),
            Some("jxl")
        );
        let encoded = std::fs::read(&done.output).expect("read");
        let parsed = jxl_oxide::JxlImage::read_with_defaults(encoded.as_slice()).expect("jxl");
        assert_eq!(parsed.pixel_format(), jxl_oxide::PixelFormat::Rgba);
    }

    #[test]
    fn heic_and_bpg_files_decode_for_tiles_and_encode_in_a_batch() {
        use still265::{ColorSpace, Effort, HeicEncodeOptions, Image, RustStillHevcEncoder};
        // The fixtures come from still265's encoder; the program itself only
        // ever decodes these formats.
        let dir = scratch_dir("hevc");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let rgb: Vec<u8> = (0..64 * 48u32)
            .flat_map(|i| [(i % 64 * 4) as u8, (i / 64 * 5) as u8, 128])
            .collect();
        let image = || Image::from_rgb8(&rgb, 64, 48, ColorSpace::Srgb, false, 8);
        let encoder = RustStillHevcEncoder::new(Effort::Fast);
        let heic = still265::encode_heic(image(), &encoder, 20, HeicEncodeOptions::default())
            .expect("heic fixture");
        let bpg = still265::encode_bpg(image(), &encoder, 20).expect("bpg fixture");
        for (name, bytes) in [("phone.heic", heic), ("old.bpg", bpg)] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).expect("fixture must write");
            let tile = thumbnail(&path).expect("the browser shows a tile");
            assert_eq!((tile.width, tile.height), (64, 48), "{name}");
            let full = decode_full(&path, false).expect("the viewer decodes it");
            assert_eq!((full.image.width, full.image.height), (64, 48), "{name}");
            let done = encode(&path, &config(true, 60.0, false), &out);
            assert_eq!(
                done.output.extension().and_then(|e| e.to_str()),
                Some("jxl")
            );
            assert_eq!(done.note, None, "{name} is encoded, not copied");
            let encoded = std::fs::read(&done.output).expect("read");
            let parsed = jxl_oxide::JxlImage::read_with_defaults(encoded.as_slice()).expect("jxl");
            assert_eq!((parsed.width(), parsed.height()), (64, 48), "{name}");
        }
    }

    #[test]
    fn source_fidelity_the_batch_stretch_is_the_preview_stretch_on_8_bit_rgb() {
        let mut preview: Vec<u8> = (0..3 * 4_096u32)
            .map(|i| (40 + i * 7 % 150) as u8)
            .collect();
        let mut batch = source::Samples::Rgb8(preview.clone());
        auto_levels(&mut preview);
        source::auto_levels(&mut batch);
        assert_eq!(batch, source::Samples::Rgb8(preview));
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
        let kept = encode(&src, &config(true, 60.0, false), &out).output;
        let bytes = std::fs::read(&kept).expect("read");
        assert!(memchr::memmem::find(&bytes, b"Exif").is_some());
        let stripped_config = EncodeConfig {
            strip_metadata: true,
            ..config(true, 60.0, false)
        };
        let stripped = encode(&src, &stripped_config, &out).output;
        let bytes = std::fs::read(&stripped).expect("read");
        assert!(memchr::memmem::find(&bytes, b"Exif").is_none());
    }

    #[test]
    fn jpeg_batch_encode_writes_file() {
        let dir = scratch_dir("jpeg");
        let src = synthetic_png(&dir, "src.png");
        let ItemDone {
            output,
            output_bytes: size,
            ..
        } = encode(&src, &config(false, 60.0, true), &dir.join("out"));
        assert_eq!(output.extension().and_then(|e| e.to_str()), Some("jpg"));
        assert!(output.is_file());
        assert_eq!(std::fs::metadata(&output).expect("stat").len(), size);
        assert!(size > 100);
    }

    #[test]
    fn an_existing_output_gets_a_suffix_instead_of_an_overwrite() {
        let dir = scratch_dir("dedupe");
        let src = synthetic_png(&dir, "src.png");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let cfg = config(false, 80.0, false);
        let first = encode(&src, &cfg, &out).output;
        assert_eq!(first.file_name().and_then(|n| n.to_str()), Some("src.jpg"));
        // A same-stem sibling (`src.jpg` beside `src.png`) and a re-run both
        // meet the existing file.
        let second = encode(&src, &cfg, &out).output;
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
            render: None,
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
            render: None,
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

    /// A RAW in a GUI batch goes through the library batch with the
    /// advanced options, so its output is the CLI's output for the same
    /// flags, byte for byte. Needs `$RAW_AUTOTUNE_TEST_RAW`.
    #[test]
    fn a_raw_in_a_gui_batch_matches_the_library_render_for_the_same_flags() {
        let Some(raw) = std::env::var_os("RAW_AUTOTUNE_TEST_RAW")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
        else {
            eprintln!("skipping: set RAW_AUTOTUNE_TEST_RAW to a .dng/.arw");
            return;
        };
        let dir = scratch_dir("raw-batch");
        let out = dir.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let args = ["--local-tone", "0.5", "--jxl-bit-depth", "8"].map(String::from);
        let mut options = (*crate::advanced::resolve_args(&args).expect("valid")).clone();
        options.format = OutputFormat::Jxl;
        options.overwrite = true;
        options.output_dir = out.clone();
        let config = EncodeConfig {
            format: OutputFormat::Jxl,
            quality: 90.0,
            autotune: true,
            strip_metadata: false,
            raw: Arc::new(options.clone()),
        };
        let items = vec![
            BatchItem {
                path: raw.clone(),
                output_dir: out.clone(),
            },
            BatchItem {
                path: synthetic_png(&dir, "other.png"),
                output_dir: out.clone(),
            },
        ];
        let (events, handle) = run_to_finish(items, config);
        handle.join().expect("batch joins");
        let gui_output = events
            .iter()
            .find_map(|event| match event {
                WorkerEvent::FileDone { path, output, .. } if *path == raw => Some(output.clone()),
                WorkerEvent::FileError { path, message } if *path == raw => {
                    panic!("RAW failed: {message}")
                }
                _ => None,
            })
            .expect("the RAW finished");
        assert_eq!(gui_output.extension().and_then(|e| e.to_str()), Some("jxl"));
        let done = events
            .iter()
            .filter(|event| matches!(event, WorkerEvent::FileDone { .. }))
            .count();
        assert_eq!(done, 2, "the PNG encodes alongside the RAW");

        let reference = dir.join("reference.jxl");
        raw_autotune::process_file(
            &raw,
            raw_autotune::OutputTarget::File(reference.clone()),
            &options,
        )
        .expect("library render");
        assert_eq!(
            std::fs::read(&gui_output).expect("gui output"),
            std::fs::read(&reference).expect("reference"),
            "the GUI must write exactly what the library writes"
        );
    }

    #[test]
    fn raw_only_listings_hold_raw_files_only() {
        let dir = scratch_dir("raw-only");
        synthetic_png(&dir, "a.png");
        std::fs::write(dir.join("b.dng"), b"not really a dng").expect("write");
        let everything = list_folder(&dir, false);
        let raw_only = list_folder(&dir, true);
        assert_eq!(everything.photos.len(), 2);
        assert_eq!(raw_only.photos.len(), 1);
        assert!(raw_only.photos[0].0.ends_with("b.dng"));
        let scan = scan_tree(&dir, &AtomicBool::new(false), true);
        let found: usize = scan.folders.iter().map(|(_, files)| files.len()).sum();
        assert_eq!(found, 1);
    }

    #[test]
    fn jxl_batch_encode_writes_file() {
        let dir = scratch_dir("jxl");
        let src = synthetic_png(&dir, "src.png");
        let output = encode(&src, &config(true, 60.0, true), &dir.join("out")).output;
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
