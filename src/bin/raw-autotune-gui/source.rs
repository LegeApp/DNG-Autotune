//! Non-RAW sources at the precision they carry, and what each output format
//! may do with them.
//!
//! The rule this module enforces: **nothing is narrowed on the way in**. A
//! 16-bit TIFF stays 16-bit, greyscale stays one channel, a wide-gamut source
//! keeps its gamut, and transparency that is actually used is never dropped.
//! Where the chosen output cannot carry what the source holds, the original
//! file is kept unchanged ([`Disposition::KeepOriginal`]) rather than being
//! damaged quietly. These rules came over from OpenArc's `image_source.rs`
//! and `codecs::jxl`; the difference is that jpxl now encodes alpha, so a
//! transparent source is encoded with its alpha instead of being stored.
//!
//! Files that are already efficiently compressed — JPEG XL, AVIF, and the
//! HEVC stills (HEIC/HEIF, BPG) — are never decoded at all:
//! [`is_passthrough`] names them and the batch copies them byte for byte.
//!
//! # What each output can carry
//!
//! | | depth | greyscale | alpha in use | colour space |
//! |---|---|---|---|---|
//! | JPEG XL | 8 or 16 | one channel, lossless | extra channel | sRGB, or Display P3 / Rec.2020 losslessly |
//! | PNG, TIFF | 8 or 16 | one channel | kept | the source's, with its ICC profile |
//! | JPEG | 8 | one channel | original kept | the source's, with its ICC profile |
//!
//! JPEG XL is the one output whose colour is *declared* rather than carried
//! in a profile, and jpxl's lossy path is defined on sRGB. So a source whose
//! profile is sRGB-like encodes as it is; one inside the sRGB gamut under
//! another encoding is converted (nothing can clip); Display P3 and Rec.2020
//! are stored losslessly under their own signalling; and anything wider that
//! the encoder cannot name keeps its original file.

use std::io::Cursor;
use std::path::Path;

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat};
use raw_autotune::{JxlColorSpace, JxlPixels, JxlSettings, OutputFormat};

use crate::metadata::{self, Metadata};

/// Decodes larger than this are refused rather than risking an allocation
/// the machine cannot satisfy (a corrupt header can claim anything).
const MAX_DECODE_PIXELS: u64 = 200_000_000;

/// A JPEG `APP1` segment holds at most 65533 payload bytes, six of which
/// are the `Exif\0\0` marker.
const MAX_JPEG_EXIF: usize = 65_527;

/// Whether `path` is an already-compressed still: copied to the output byte
/// for byte, never decoded and re-encoded. Re-encoding one could only lose a
/// generation, and nothing here decodes HEIC/HEIF or BPG at all.
pub fn is_passthrough(path: &Path) -> bool {
    passthrough_kind(path).is_some()
}

/// What a passthrough file is, for messages: `"JPEG XL"`, `"HEIC"`, … The
/// one list of passthrough extensions.
pub fn passthrough_kind(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "jxl" => "JPEG XL",
        "avif" => "AVIF",
        "heic" | "heif" | "hif" => "HEIC",
        "bpg" => "BPG",
        _ => return None,
    })
}

/// Interleaved samples in the shape the source has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Samples {
    Gray8(Vec<u8>),
    Gray16(Vec<u16>),
    Rgb8(Vec<u8>),
    Rgb16(Vec<u16>),
    /// Straight alpha, and at least one pixel is not fully opaque: an alpha
    /// channel that carries nothing is dropped on the way in.
    Rgba8(Vec<u8>),
    Rgba16(Vec<u16>),
}

impl Samples {
    /// Bits per sample: 8 or 16.
    pub const fn bit_depth(&self) -> u8 {
        match self {
            Self::Gray8(_) | Self::Rgb8(_) | Self::Rgba8(_) => 8,
            Self::Gray16(_) | Self::Rgb16(_) | Self::Rgba16(_) => 16,
        }
    }

    pub const fn is_gray(&self) -> bool {
        matches!(self, Self::Gray8(_) | Self::Gray16(_))
    }

    /// Whether transparency is in use.
    pub const fn has_alpha(&self) -> bool {
        matches!(self, Self::Rgba8(_) | Self::Rgba16(_))
    }

    fn as_jxl(&self) -> JxlPixels<'_> {
        match self {
            Self::Gray8(v) => JxlPixels::Gray8(v),
            Self::Gray16(v) => JxlPixels::Gray16(v),
            Self::Rgb8(v) => JxlPixels::Rgb8(v),
            Self::Rgb16(v) => JxlPixels::Rgb16(v),
            Self::Rgba8(v) => JxlPixels::Rgba8(v),
            Self::Rgba16(v) => JxlPixels::Rgba16(v),
        }
    }

    /// The samples as an `image` buffer, for the PNG, TIFF and JPEG writers.
    fn into_dynamic(self, width: u32, height: u32) -> Option<DynamicImage> {
        use image::ImageBuffer;
        Some(match self {
            Self::Gray8(v) => DynamicImage::ImageLuma8(ImageBuffer::from_raw(width, height, v)?),
            Self::Gray16(v) => DynamicImage::ImageLuma16(ImageBuffer::from_raw(width, height, v)?),
            Self::Rgb8(v) => DynamicImage::ImageRgb8(ImageBuffer::from_raw(width, height, v)?),
            Self::Rgb16(v) => DynamicImage::ImageRgb16(ImageBuffer::from_raw(width, height, v)?),
            Self::Rgba8(v) => DynamicImage::ImageRgba8(ImageBuffer::from_raw(width, height, v)?),
            Self::Rgba16(v) => DynamicImage::ImageRgba16(ImageBuffer::from_raw(width, height, v)?),
        })
    }
}

/// One decoded source: upright, at its own depth and channel count, still in
/// its own colour space (described by `meta.icc`).
#[derive(Debug, Clone)]
pub struct Source {
    pub width: u32,
    pub height: u32,
    pub samples: Samples,
    pub meta: Metadata,
    /// The file was lossily compressed (JPEG, lossy WebP). A lossless
    /// re-encode of such a file only grows it.
    pub lossy: bool,
}

/// Decode a non-RAW file at full fidelity.
pub fn load(bytes: &[u8]) -> Result<Source, String> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("could not read image: {e}"))?;
    let format = reader.format();
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("could not decode image: {e}"))?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || u64::from(width).saturating_mul(u64::from(height)) > MAX_DECODE_PIXELS
    {
        return Err(format!("unsupported image size {width}×{height}"));
    }
    // Metadata first: the decoder is consumed by the pixel decode.
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut meta = Metadata {
        exif: decoder.exif_metadata().ok().flatten(),
        xmp: decoder.xmp_metadata().ok().flatten(),
        icc: decoder.icc_profile().ok().flatten(),
    };
    // The TIFF decoder exposes no EXIF block; rebuild one from the IFDs.
    if meta.exif.is_none() && format == Some(ImageFormat::Tiff) {
        meta.exif = metadata::exif_from_tiff(bytes);
    }
    let mut dynamic =
        DynamicImage::from_decoder(decoder).map_err(|e| format!("could not decode image: {e}"))?;
    let rotated = orientation != Orientation::NoTransforms;
    dynamic.apply_orientation(orientation);
    let (width, height) = (dynamic.width(), dynamic.height());
    let samples = samples_from(dynamic);
    meta.normalize(width, height, rotated);
    if samples.is_gray() {
        // `normalize` keeps RGB profiles only; an RGB profile on one grey
        // channel would describe samples that are not there.
        meta.icc = None;
    }
    let lossy = match format {
        Some(ImageFormat::Jpeg) => true,
        Some(ImageFormat::WebP) => webp_is_lossy(bytes),
        _ => false,
    };
    Ok(Source {
        width,
        height,
        samples,
        meta,
        lossy,
    })
}

/// The widest representation that invents no precision and drops none.
///
/// The match is on the decoded buffer's own variant, so an 8-bit PNG is not
/// promoted to 16 bits and a 16-bit TIFF is not demoted to 8. An alpha
/// channel is kept only when some pixel uses it.
pub fn samples_from(image: DynamicImage) -> Samples {
    match image {
        DynamicImage::ImageLuma8(buf) => Samples::Gray8(buf.into_raw()),
        DynamicImage::ImageLuma16(buf) => Samples::Gray16(buf.into_raw()),
        DynamicImage::ImageRgb8(buf) => Samples::Rgb8(buf.into_raw()),
        DynamicImage::ImageRgb16(buf) => Samples::Rgb16(buf.into_raw()),
        DynamicImage::ImageLumaA8(buf) => {
            let raw = buf.into_raw();
            if raw.chunks_exact(2).all(|px| px[1] == u8::MAX) {
                Samples::Gray8(raw.chunks_exact(2).map(|px| px[0]).collect())
            } else {
                // jpxl has no grey-plus-alpha entry; RGBA keeps the alpha.
                Samples::Rgba8(
                    raw.chunks_exact(2)
                        .flat_map(|px| [px[0], px[0], px[0], px[1]])
                        .collect(),
                )
            }
        }
        DynamicImage::ImageLumaA16(buf) => {
            let raw = buf.into_raw();
            if raw.chunks_exact(2).all(|px| px[1] == u16::MAX) {
                Samples::Gray16(raw.chunks_exact(2).map(|px| px[0]).collect())
            } else {
                Samples::Rgba16(
                    raw.chunks_exact(2)
                        .flat_map(|px| [px[0], px[0], px[0], px[1]])
                        .collect(),
                )
            }
        }
        DynamicImage::ImageRgba8(buf) => {
            let raw = buf.into_raw();
            if raw.chunks_exact(4).all(|px| px[3] == u8::MAX) {
                Samples::Rgb8(
                    raw.chunks_exact(4)
                        .flat_map(|px| [px[0], px[1], px[2]])
                        .collect(),
                )
            } else {
                Samples::Rgba8(raw)
            }
        }
        DynamicImage::ImageRgba16(buf) => {
            let raw = buf.into_raw();
            if raw.chunks_exact(4).all(|px| px[3] == u16::MAX) {
                Samples::Rgb16(
                    raw.chunks_exact(4)
                        .flat_map(|px| [px[0], px[1], px[2]])
                        .collect(),
                )
            } else {
                Samples::Rgba16(raw)
            }
        }
        // 32-bit float buffers (OpenEXR, Radiance HDR) and anything `image`
        // adds later: taken at JPEG XL's 16-bit integer ceiling, not at 8.
        other => {
            if other.color().has_alpha() {
                samples_from(DynamicImage::ImageRgba16(other.into_rgba16()))
            } else {
                Samples::Rgb16(other.into_rgb16().into_raw())
            }
        }
    }
}

/// Whether a WebP file holds lossy (`VP8 `) image data. An extended file is
/// lossy when any of its chunks is.
fn webp_is_lossy(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let mut at = 12usize;
    while let Some(header) = bytes.get(at..at + 8) {
        if &header[..4] == b"VP8 " {
            return true;
        }
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        // Chunks are padded to an even length.
        at = at
            .saturating_add(8)
            .saturating_add(size)
            .saturating_add(size & 1);
    }
    false
}

// --- auto-levels ------------------------------------------------------------------

/// Mild deterministic auto-levels at the source's own depth: a per-channel
/// percentile stretch (p1..p99 mapped to the full range). Alpha is left
/// alone. On 8-bit RGB this is the stretch the viewer previews.
pub fn auto_levels(samples: &mut Samples) {
    match samples {
        Samples::Gray8(v) => stretch(v, 1, 1, u8::MAX),
        Samples::Rgb8(v) => stretch(v, 3, 3, u8::MAX),
        Samples::Rgba8(v) => stretch(v, 4, 3, u8::MAX),
        Samples::Gray16(v) => stretch(v, 1, 1, u16::MAX),
        Samples::Rgb16(v) => stretch(v, 3, 3, u16::MAX),
        Samples::Rgba16(v) => stretch(v, 4, 3, u16::MAX),
    }
}

/// Stretch the first `colour` channels of every `stride`-sample pixel.
fn stretch<T>(data: &mut [T], stride: usize, colour: usize, max: T)
where
    T: Copy + Into<u32> + TryFrom<u32>,
{
    if data.len() < stride {
        return;
    }
    let top: u32 = max.into();
    let bins = top as usize + 1;
    // Sample every 16th pixel so 50 MP images stay cheap. A histogram gives
    // the same order statistics as sorting the samples, in one pass.
    let mut hist = vec![vec![0u32; bins]; colour];
    let mut count = 0usize;
    for px in data.chunks_exact(stride).step_by(16) {
        for (channel, hist) in hist.iter_mut().enumerate() {
            hist[px[channel].into() as usize] += 1;
        }
        count += 1;
    }
    let maps: Vec<Vec<T>> = hist
        .iter()
        .map(|hist| {
            let lo = f64::from(nth_sample(hist, count / 100).max(1));
            let hi = f64::from(nth_sample(hist, count * 99 / 100).max(1));
            (0..=top)
                .map(|v| {
                    let stretched = if hi > lo {
                        (f64::from(v) - lo) * f64::from(top) / (hi - lo)
                    } else {
                        f64::from(v)
                    };
                    let value = stretched.round().clamp(0.0, f64::from(top)) as u32;
                    T::try_from(value).unwrap_or(max)
                })
                .collect()
        })
        .collect();
    for px in data.chunks_exact_mut(stride) {
        for (channel, map) in maps.iter().enumerate() {
            px[channel] = map[px[channel].into() as usize];
        }
    }
}

/// The `k`th smallest sample (0-based) of a histogram.
fn nth_sample(hist: &[u32], k: usize) -> u32 {
    let mut seen = 0usize;
    for (value, &n) in hist.iter().enumerate() {
        seen += n as usize;
        if seen > k {
            return value as u32;
        }
    }
    hist.len().saturating_sub(1) as u32
}

// --- colour -----------------------------------------------------------------------

/// How a source's colour relates to what JPEG XL output can declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gamut {
    /// sRGB, or no usable profile (which is read as sRGB).
    Srgb,
    /// Exactly a space the encoder can declare without touching the samples.
    Declared(JxlColorSpace),
    /// Inside the sRGB gamut under another encoding (another tone curve, or
    /// narrower primaries): converting to sRGB clips nothing.
    WithinSrgb,
    /// Wider than sRGB, and not a space the encoder can declare.
    Wide,
}

/// A profile matches a reference when the round trip through it moves no
/// probe by more than this (16-bit units; about a third of an 8-bit step).
const SAME_SPACE_TOLERANCE: i32 = 96;

/// A primary counts as outside sRGB when it needs this much negative light
/// from another sRGB primary. sRGB re-issues differ from each other by less.
const OUTSIDE_SRGB: f64 = 0.01;

/// Classify an ICC profile. `None`, a non-RGB profile and one that cannot be
/// parsed are all [`Gamut::Srgb`]: the samples are taken as sRGB, which is
/// what every viewer does with an untagged file.
pub fn classify(icc: Option<&[u8]>) -> Gamut {
    use moxcms::ColorProfile;
    let Some(icc) = icc.filter(|icc| metadata::is_rgb_profile(icc)) else {
        return Gamut::Srgb;
    };
    let Ok(profile) = ColorProfile::new_from_slice(icc) else {
        return Gamut::Srgb;
    };
    let srgb = ColorProfile::new_srgb();
    if same_space(&profile, &srgb) {
        return Gamut::Srgb;
    }
    if same_space(&profile, &ColorProfile::new_display_p3()) {
        return Gamut::Declared(JxlColorSpace::DisplayP3);
    }
    if same_space(&profile, &rec2020_srgb_curve(&srgb)) {
        return Gamut::Declared(JxlColorSpace::Rec2020);
    }
    if outside_srgb(&profile, &srgb) {
        Gamut::Wide
    } else {
        Gamut::WithinSrgb
    }
}

/// Rec.2020 primaries under the sRGB transfer function: what jpxl's
/// `Rec2020` colour space declares.
fn rec2020_srgb_curve(srgb: &moxcms::ColorProfile) -> moxcms::ColorProfile {
    let mut profile = moxcms::ColorProfile::new_bt2020();
    profile.red_trc = srgb.red_trc.clone();
    profile.green_trc = srgb.green_trc.clone();
    profile.blue_trc = srgb.blue_trc.clone();
    // The coded description would otherwise override the curves just set.
    profile.cicp = None;
    profile
}

/// Whether `profile` and `reference` describe the same colours for the same
/// samples: a transform between them leaves a spread of probes where they
/// were. Comparing behaviour, not tags, treats every re-issue of a profile
/// (v2, v4, compact, vendor copies) alike.
fn same_space(profile: &moxcms::ColorProfile, reference: &moxcms::ColorProfile) -> bool {
    use moxcms::{Layout, TransformOptions};
    let Ok(transform) = profile.create_transform_16bit(
        Layout::Rgb,
        reference,
        Layout::Rgb,
        TransformOptions::default(),
    ) else {
        return false;
    };
    // A grey ramp finds a different tone curve; the saturated and mixed
    // colours find different primaries.
    let levels = [0u16, 4_096, 16_384, 32_768, 49_152, 65_535];
    let mut probes = Vec::new();
    for &level in &levels {
        probes.extend([level, level, level]);
        probes.extend([level, 0, 0]);
        probes.extend([0, level, 0]);
        probes.extend([0, 0, level]);
        probes.extend([level, level / 2, level / 4]);
        probes.extend([level / 4, level, level / 2]);
    }
    let mut out = vec![0u16; probes.len()];
    if transform.transform(&probes, &mut out).is_err() {
        return false;
    }
    probes
        .iter()
        .zip(&out)
        .all(|(&a, &b)| (i32::from(a) - i32::from(b)).abs() <= SAME_SPACE_TOLERANCE)
}

/// Whether `profile` cannot be shown to fit inside the sRGB gamut: one of
/// its primaries, expressed in linear sRGB, needs a negative amount of some
/// sRGB primary. Both sets of colorants are relative to the same D50
/// connection space, so they compare directly. A profile without usable
/// colorants (LUT-based) gives no primaries to test, so it is treated as
/// wide: converting it could clip, and nothing here could tell.
fn outside_srgb(profile: &moxcms::ColorProfile, srgb: &moxcms::ColorProfile) -> bool {
    let column = |c: &moxcms::Xyzd| [c.x, c.y, c.z];
    let m = [
        column(&srgb.red_colorant),
        column(&srgb.green_colorant),
        column(&srgb.blue_colorant),
    ];
    // `m` holds the sRGB primaries as columns; solve m·rgb = xyz by Cramer.
    let det3 = |a: [f64; 3], b: [f64; 3], c: [f64; 3]| {
        a[0] * (b[1] * c[2] - b[2] * c[1]) - b[0] * (a[1] * c[2] - a[2] * c[1])
            + c[0] * (a[1] * b[2] - a[2] * b[1])
    };
    let det = det3(m[0], m[1], m[2]);
    if det.abs() < 1e-9 {
        return true;
    }
    [
        &profile.red_colorant,
        &profile.green_colorant,
        &profile.blue_colorant,
    ]
    .into_iter()
    .map(column)
    .any(|xyz| {
        if xyz[0] + xyz[1] + xyz[2] <= 0.0 {
            return true;
        }
        let rgb = [
            det3(xyz, m[1], m[2]) / det,
            det3(m[0], xyz, m[2]) / det,
            det3(m[0], m[1], xyz) / det,
        ];
        let scale = rgb.iter().fold(0.0f64, |acc, v| acc.max(v.abs()));
        scale > 0.0 && rgb.iter().any(|v| v / scale < -OUTSIDE_SRGB)
    })
}

/// Convert colour samples from `icc` to sRGB at their own depth, in place.
/// Alpha passes through. False when no transform could be built, in which
/// case the samples are untouched.
fn convert_to_srgb(samples: &mut Samples, icc: &[u8]) -> bool {
    use moxcms::{ColorProfile, Layout, TransformOptions};
    let Ok(profile) = ColorProfile::new_from_slice(icc) else {
        return false;
    };
    let srgb = ColorProfile::new_srgb();
    let options = TransformOptions::default();
    // Whole pixels per chunk for either layout; keeps the scratch small.
    const CHUNK: usize = 12 * 16 * 1024;
    macro_rules! run {
        ($data:expr, $layout:expr, $build:ident, $zero:expr) => {{
            let Ok(transform) = profile.$build($layout, &srgb, $layout, options) else {
                return false;
            };
            let mut scratch = vec![$zero; CHUNK.min($data.len())];
            for chunk in $data.chunks_mut(CHUNK) {
                let out = &mut scratch[..chunk.len()];
                if transform.transform(chunk, out).is_err() {
                    return false;
                }
                chunk.copy_from_slice(out);
            }
            true
        }};
    }
    match samples {
        Samples::Rgb8(v) => run!(v, Layout::Rgb, create_transform_8bit, 0u8),
        Samples::Rgba8(v) => run!(v, Layout::Rgba, create_transform_8bit, 0u8),
        Samples::Rgb16(v) => run!(v, Layout::Rgb, create_transform_16bit, 0u16),
        Samples::Rgba16(v) => run!(v, Layout::Rgba, create_transform_16bit, 0u16),
        Samples::Gray8(_) | Samples::Gray16(_) => false,
    }
}

// --- encoding ---------------------------------------------------------------------

/// What became of one source.
#[derive(Debug)]
pub enum Disposition {
    /// Encoded bytes for a file with this extension. `note` says anything the
    /// user did not ask for but should know, such as a forced lossless track.
    Encoded {
        extension: &'static str,
        bytes: Vec<u8>,
        note: Option<String>,
    },
    /// The chosen output cannot carry this source; keep the original file.
    /// The string says why, as the end of "kept the original: …".
    KeepOriginal(String),
}

/// What the encode needs from the batch settings.
#[derive(Debug, Clone, Copy)]
pub struct EncodeRequest<'a> {
    pub format: OutputFormat,
    /// JPEG XL: minimum SSIMULACRA2 score (100 = lossless). JPEG: quality.
    pub quality: f32,
    /// Carry EXIF and XMP. The ICC profile is colour, not privacy, so it is
    /// honoured either way.
    pub keep_metadata: bool,
    /// Speed, lossless effort and fallback for JPEG XL.
    pub jxl: &'a JxlSettings,
}

/// Encode `source` for `request`, or say that the original must be kept.
pub fn encode(source: Source, request: &EncodeRequest<'_>) -> Result<Disposition, String> {
    match request.format {
        OutputFormat::Jxl => encode_jxl(source, request),
        OutputFormat::Jpeg => encode_jpeg(source, request),
        OutputFormat::Png | OutputFormat::Tiff => encode_lossless_raster(source, request),
    }
}

fn encode_jxl(mut source: Source, request: &EncodeRequest<'_>) -> Result<Disposition, String> {
    let settings = JxlSettings {
        quality: request.quality.clamp(1.0, 100.0).round() as u8,
        bit_depth: source.samples.bit_depth(),
        ..*request.jxl
    };
    let gamut = if source.samples.is_gray() {
        Gamut::Srgb
    } else {
        classify(source.meta.icc.as_deref())
    };
    let color_space = match gamut {
        Gamut::Srgb => JxlColorSpace::Srgb,
        Gamut::WithinSrgb => {
            let converted = source
                .meta
                .icc
                .as_deref()
                .is_some_and(|icc| convert_to_srgb(&mut source.samples, icc));
            if !converted {
                return Ok(Disposition::KeepOriginal(
                    "its colour profile could not be converted for JPEG XL".to_owned(),
                ));
            }
            JxlColorSpace::Srgb
        }
        Gamut::Declared(space) => {
            // Only the lossless track can declare this space. Unpacking a
            // lossy file into lossless JPEG XL makes it several times larger
            // and no better, so such a file is kept as it is.
            if source.lossy && !settings.is_lossless() {
                return Ok(Disposition::KeepOriginal(format!(
                    "it is a lossy {} file, which JPEG XL could only store losslessly and larger",
                    space.as_str()
                )));
            }
            space
        }
        Gamut::Wide => {
            return Ok(Disposition::KeepOriginal(
                "its colour profile is wider than sRGB and JPEG XL output cannot declare it"
                    .to_owned(),
            ));
        }
    };
    let pixels = source.samples.as_jxl();
    let note = (!settings.is_lossless()
        && raw_autotune::jxl_requires_lossless(&pixels, color_space))
    .then(|| {
        if pixels.is_gray() {
            "greyscale: stored losslessly".to_owned()
        } else {
            format!("{}: stored losslessly", color_space.as_str())
        }
    });
    let exif = source
        .meta
        .exif
        .as_ref()
        .filter(|e| request.keep_metadata && metadata::is_tiff_blob(e))
        .cloned();
    let mut bytes = raw_autotune::encode_jxl_pixels(
        source.width,
        source.height,
        pixels,
        color_space,
        &settings,
        exif,
    )
    .map_err(|e| format!("{e:#}"))?;
    if request.keep_metadata
        && let Some(xmp) = &source.meta.xmp
    {
        metadata::append_jxl_xmp(&mut bytes, xmp);
    }
    Ok(Disposition::Encoded {
        extension: "jxl",
        bytes,
        note,
    })
}

fn encode_jpeg(source: Source, request: &EncodeRequest<'_>) -> Result<Disposition, String> {
    if source.samples.has_alpha() {
        return Ok(Disposition::KeepOriginal(
            "JPEG cannot carry its transparency".to_owned(),
        ));
    }
    let Source {
        width,
        height,
        samples,
        meta,
        ..
    } = source;
    // JPEG is an 8-bit format: choosing it is choosing 8 bits. The rounding
    // is the library writer's.
    let narrow = |v: Vec<u16>| -> Vec<u8> {
        v.into_iter()
            .map(|s| ((u32::from(s) + 128) / 257) as u8)
            .collect()
    };
    let (data, colour) = match samples {
        Samples::Gray8(v) => (v, image::ExtendedColorType::L8),
        Samples::Gray16(v) => (narrow(v), image::ExtendedColorType::L8),
        Samples::Rgb8(v) => (v, image::ExtendedColorType::Rgb8),
        Samples::Rgb16(v) => (narrow(v), image::ExtendedColorType::Rgb8),
        Samples::Rgba8(_) | Samples::Rgba16(_) => unreachable!("alpha returned above"),
    };
    let quality = request.quality.clamp(1.0, 100.0).round() as u8;
    let mut buf = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    // The pixels stay in the source colour space, so its profile always
    // travels: stripping metadata must never shift colours.
    if let Some(icc) = &meta.icc {
        let _ = encoder.set_icc_profile(icc.clone());
    }
    if request.keep_metadata
        && let Some(exif) = meta.exif.as_ref().filter(|e| e.len() <= MAX_JPEG_EXIF)
    {
        let _ = encoder.set_exif_metadata(exif.clone());
    }
    encoder
        .write_image(&data, width, height, colour)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    if request.keep_metadata
        && let Some(xmp) = &meta.xmp
    {
        metadata::insert_jpeg_xmp(&mut buf, xmp);
    }
    Ok(Disposition::Encoded {
        extension: "jpg",
        bytes: buf,
        note: None,
    })
}

/// PNG and TIFF carry every shape a source can have, so the samples are
/// written exactly as decoded, with the source's own profile.
fn encode_lossless_raster(
    source: Source,
    request: &EncodeRequest<'_>,
) -> Result<Disposition, String> {
    let Source {
        width,
        height,
        samples,
        meta,
        ..
    } = source;
    let image = samples
        .into_dynamic(width, height)
        .ok_or_else(|| "decoder returned a truncated image".to_owned())?;
    let colour = image.color().into();
    let png = request.format == OutputFormat::Png;
    let mut buf = Cursor::new(Vec::new());
    if png {
        let mut encoder = image::codecs::png::PngEncoder::new(&mut buf);
        if let Some(icc) = &meta.icc {
            let _ = encoder.set_icc_profile(icc.clone());
        }
        if request.keep_metadata
            && let Some(exif) = meta.exif.as_ref().filter(|e| metadata::is_tiff_blob(e))
        {
            let _ = encoder.set_exif_metadata(exif.clone());
        }
        encoder
            .write_image(image.as_bytes(), width, height, colour)
            .map_err(|e| format!("PNG encode failed: {e}"))?;
    } else {
        // `image`'s TIFF encoder carries the ICC profile but has no EXIF
        // IFD; RAW sources get the library's full TIFF writer instead.
        let mut encoder = image::codecs::tiff::TiffEncoder::new(&mut buf);
        if let Some(icc) = &meta.icc {
            let _ = encoder.set_icc_profile(icc.clone());
        }
        encoder
            .write_image(image.as_bytes(), width, height, colour)
            .map_err(|e| format!("TIFF encode failed: {e}"))?;
    }
    Ok(Disposition::Encoded {
        extension: if png { "png" } else { "tif" },
        bytes: buf.into_inner(),
        note: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, ImageBuffer, Luma, Rgb, RgbImage, Rgba, RgbaImage};

    const SETTINGS: JxlSettings = JxlSettings::archive();

    fn request(format: OutputFormat, quality: f32) -> EncodeRequest<'static> {
        EncodeRequest {
            format,
            quality,
            keep_metadata: true,
            jxl: &SETTINGS,
        }
    }

    /// `image` saved in `format`, as file bytes.
    fn file_bytes(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image
            .write_to(&mut out, format)
            .expect("fixture must encode");
        out.into_inner()
    }

    /// An 8-bit RGB PNG carrying `profile`, a gradient that reaches every
    /// primary at full strength.
    fn png_with_profile(profile: &moxcms::ColorProfile) -> Vec<u8> {
        let image = RgbImage::from_fn(32, 32, |x, y| {
            Rgb([
                (x * 8 + 7) as u8,
                (y * 8 + 7) as u8,
                ((x + y) * 4 + 7) as u8,
            ])
        });
        let mut out = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut out);
        encoder
            .set_icc_profile(profile.encode().expect("profile must serialise"))
            .expect("png carries a profile");
        encoder
            .write_image(image.as_raw(), 32, 32, image::ExtendedColorType::Rgb8)
            .expect("png");
        out
    }

    fn jxl(disposition: Disposition) -> (Vec<u8>, Option<String>) {
        match disposition {
            Disposition::Encoded {
                extension: "jxl",
                bytes,
                note,
            } => (bytes, note),
            other => panic!("expected JPEG XL bytes, got {other:?}"),
        }
    }

    fn parse(bytes: &[u8]) -> jxl_oxide::JxlImage {
        jxl_oxide::JxlImage::read_with_defaults(bytes).expect("jxl-oxide must parse the output")
    }

    /// Every channel of the first frame, interleaved, scaled to `0.0..=1.0`.
    fn decoded_samples(image: &jxl_oxide::JxlImage) -> Vec<f32> {
        image
            .render_frame(0)
            .expect("frame must render")
            .image_all_channels()
            .buf()
            .to_vec()
    }

    #[test]
    fn source_fidelity_a_16_bit_tiff_encodes_at_16_bits() {
        let image = ImageBuffer::<Rgb<u16>, _>::from_fn(48, 40, |x, y| {
            Rgb([(x * 1_300) as u16, (y * 1_600) as u16, 40_001])
        });
        let tiff = file_bytes(&DynamicImage::ImageRgb16(image.clone()), ImageFormat::Tiff);
        let source = load(&tiff).expect("tiff must decode");
        assert_eq!(source.samples, Samples::Rgb16(image.clone().into_raw()));
        assert!(!source.lossy);

        // Lossy and lossless both declare the source's 16 bits.
        for quality in [60.0, 100.0] {
            let (bytes, note) = jxl(encode(source.clone(), &request(OutputFormat::Jxl, quality))
                .expect("jxl must encode"));
            let parsed = parse(&bytes);
            assert_eq!(
                parsed.image_header().metadata.bit_depth.bits_per_sample(),
                16
            );
            assert_eq!(parsed.pixel_format(), jxl_oxide::PixelFormat::Rgb);
            assert_eq!(note, None, "nothing was forced on a plain sRGB source");
            if quality == 100.0 {
                let decoded = decoded_samples(&parsed);
                for (got, want) in decoded.iter().zip(image.as_raw()) {
                    assert!(
                        (got * 65_535.0 - f32::from(*want)).abs() < 0.5,
                        "lossless must return the 16-bit sample {want}, got {got}"
                    );
                }
            }
        }

        // PNG keeps 16 bits; JPEG is an 8-bit format and says so by narrowing.
        let Disposition::Encoded { bytes, .. } =
            encode(source.clone(), &request(OutputFormat::Png, 90.0)).expect("png")
        else {
            panic!("png carries 16-bit RGB");
        };
        assert_eq!(load(&bytes).expect("png").samples, source.samples);
        let Disposition::Encoded { bytes, .. } =
            encode(source, &request(OutputFormat::Jpeg, 90.0)).expect("jpeg")
        else {
            panic!("jpeg carries opaque RGB");
        };
        assert_eq!(load(&bytes).expect("jpeg").samples.bit_depth(), 8);
    }

    #[test]
    fn source_fidelity_an_8_bit_source_is_not_promoted() {
        let image = RgbImage::from_fn(40, 40, |x, y| Rgb([(x * 6) as u8, (y * 6) as u8, 90]));
        let png = file_bytes(&DynamicImage::ImageRgb8(image), ImageFormat::Png);
        let source = load(&png).expect("png must decode");
        assert_eq!(source.samples.bit_depth(), 8);
        let (bytes, _) = jxl(encode(source, &request(OutputFormat::Jxl, 60.0)).expect("jxl"));
        assert_eq!(
            parse(&bytes)
                .image_header()
                .metadata
                .bit_depth
                .bits_per_sample(),
            8
        );
    }

    #[test]
    fn source_fidelity_greyscale_stays_one_channel() {
        let image = GrayImage::from_fn(40, 32, |x, y| Luma([(x * 5 + y) as u8]));
        let png = file_bytes(&DynamicImage::ImageLuma8(image.clone()), ImageFormat::Png);
        let source = load(&png).expect("png must decode");
        assert_eq!(source.samples, Samples::Gray8(image.clone().into_raw()));

        // The lossy track has no one-channel form, so grey goes lossless
        // rather than being tripled into RGB — and the user is told.
        let (bytes, note) =
            jxl(encode(source.clone(), &request(OutputFormat::Jxl, 60.0)).expect("jxl"));
        let parsed = parse(&bytes);
        assert_eq!(parsed.pixel_format(), jxl_oxide::PixelFormat::Gray);
        assert_eq!(note.as_deref(), Some("greyscale: stored losslessly"));
        for (got, want) in decoded_samples(&parsed).iter().zip(image.as_raw()) {
            assert!((got * 255.0 - f32::from(*want)).abs() < 0.01);
        }

        for format in [OutputFormat::Png, OutputFormat::Tiff, OutputFormat::Jpeg] {
            let Disposition::Encoded { bytes, .. } =
                encode(source.clone(), &request(format, 90.0)).expect("encode")
            else {
                panic!("{format:?} carries greyscale");
            };
            assert!(
                load(&bytes).expect("round trip").samples.is_gray(),
                "{format:?} must stay one channel"
            );
        }
    }

    #[test]
    fn source_fidelity_a_16_bit_greyscale_source_keeps_both() {
        let image =
            ImageBuffer::<Luma<u16>, _>::from_fn(24, 24, |x, y| Luma([(x * 2_500 + y) as u16]));
        let png = file_bytes(&DynamicImage::ImageLuma16(image.clone()), ImageFormat::Png);
        let source = load(&png).expect("png must decode");
        assert_eq!(source.samples, Samples::Gray16(image.into_raw()));
        let (bytes, _) = jxl(encode(source, &request(OutputFormat::Jxl, 60.0)).expect("jxl"));
        let parsed = parse(&bytes);
        assert_eq!(parsed.pixel_format(), jxl_oxide::PixelFormat::Gray);
        assert_eq!(
            parsed.image_header().metadata.bit_depth.bits_per_sample(),
            16
        );
    }

    #[test]
    fn source_fidelity_an_opaque_alpha_channel_is_dropped() {
        let image = RgbaImage::from_fn(16, 16, |x, y| Rgba([x as u8, y as u8, 7, 255]));
        let png = file_bytes(&DynamicImage::ImageRgba8(image), ImageFormat::Png);
        let source = load(&png).expect("png must decode");
        assert!(
            matches!(source.samples, Samples::Rgb8(_)),
            "an alpha of all 255 carries nothing"
        );
        let luma_alpha = ImageBuffer::<image::LumaA<u8>, _>::from_fn(16, 16, |x, _| {
            image::LumaA([x as u8, 255])
        });
        let png = file_bytes(&DynamicImage::ImageLumaA8(luma_alpha), ImageFormat::Png);
        assert!(matches!(
            load(&png).expect("png").samples,
            Samples::Gray8(_)
        ));
    }

    #[test]
    fn source_fidelity_alpha_in_use_is_never_encoded_away() {
        let image = RgbaImage::from_fn(48, 48, |x, y| {
            Rgba([
                (x * 5) as u8,
                (y * 5) as u8,
                60,
                if x < 24 { 255 } else { 96 },
            ])
        });
        let png = file_bytes(&DynamicImage::ImageRgba8(image.clone()), ImageFormat::Png);
        let source = load(&png).expect("png must decode");
        assert_eq!(source.samples, Samples::Rgba8(image.clone().into_raw()));

        // JPEG XL carries the alpha, on the lossy track and the lossless one.
        for quality in [60.0, 100.0] {
            let (bytes, _) =
                jxl(encode(source.clone(), &request(OutputFormat::Jxl, quality)).expect("jxl"));
            let parsed = parse(&bytes);
            assert_eq!(parsed.pixel_format(), jxl_oxide::PixelFormat::Rgba);
            let decoded = decoded_samples(&parsed);
            for (got, want) in decoded.chunks_exact(4).zip(image.as_raw().chunks_exact(4)) {
                assert!(
                    (got[3] * 255.0 - f32::from(want[3])).abs() < 0.01,
                    "alpha must come back exactly at quality {quality}"
                );
            }
        }

        // PNG and TIFF carry it; JPEG cannot, so the original is kept.
        for format in [OutputFormat::Png, OutputFormat::Tiff] {
            let Disposition::Encoded { bytes, .. } =
                encode(source.clone(), &request(format, 90.0)).expect("encode")
            else {
                panic!("{format:?} carries alpha");
            };
            assert_eq!(load(&bytes).expect("round trip").samples, source.samples);
        }
        match encode(source, &request(OutputFormat::Jpeg, 90.0)).expect("jpeg") {
            Disposition::KeepOriginal(reason) => assert!(reason.contains("transparency")),
            other => panic!("JPEG must not drop transparency, got {other:?}"),
        }
    }

    #[test]
    fn source_fidelity_profiles_are_classified_by_what_they_mean() {
        use moxcms::ColorProfile;
        let icc = |profile: ColorProfile| profile.encode().expect("profile must serialise");
        assert_eq!(classify(None), Gamut::Srgb);
        assert_eq!(classify(Some(b"not a profile")), Gamut::Srgb);
        assert_eq!(classify(Some(&icc(ColorProfile::new_srgb()))), Gamut::Srgb);
        assert_eq!(
            classify(Some(&icc(ColorProfile::new_display_p3()))),
            Gamut::Declared(JxlColorSpace::DisplayP3)
        );
        assert_eq!(
            classify(Some(&icc(rec2020_srgb_curve(&ColorProfile::new_srgb())))),
            Gamut::Declared(JxlColorSpace::Rec2020)
        );
        // Wider than sRGB, and nothing the encoder can name.
        assert_eq!(
            classify(Some(&icc(ColorProfile::new_adobe_rgb()))),
            Gamut::Wide
        );
        assert_eq!(
            classify(Some(&icc(ColorProfile::new_pro_photo_rgb()))),
            Gamut::Wide
        );
        assert_eq!(
            classify(Some(&icc(ColorProfile::new_bt2020()))),
            Gamut::Wide
        );
        // No colorants to test (as in a LUT-only profile): not provably
        // inside sRGB, so never converted.
        let mut no_colorants = ColorProfile::new_adobe_rgb();
        no_colorants.red_colorant = moxcms::Xyzd::default();
        assert!(outside_srgb(&no_colorants, &ColorProfile::new_srgb()));
        // sRGB primaries under a linear curve: not sRGB, but nothing to clip.
        let mut linear = ColorProfile::new_srgb();
        let curve = Some(moxcms::ToneReprCurve::Lut(Vec::new()));
        (linear.red_trc, linear.green_trc, linear.blue_trc) = (curve.clone(), curve.clone(), curve);
        linear.cicp = None;
        assert_eq!(classify(Some(&icc(linear))), Gamut::WithinSrgb);
    }

    #[test]
    fn source_fidelity_display_p3_is_declared_not_clipped_to_srgb() {
        let png = png_with_profile(&moxcms::ColorProfile::new_display_p3());
        let source = load(&png).expect("png must decode");
        let Samples::Rgb8(original) = source.samples.clone() else {
            panic!("an RGB png");
        };
        let (bytes, note) =
            jxl(encode(source, &request(OutputFormat::Jxl, 60.0)).expect("jxl must encode"));
        assert_eq!(note.as_deref(), Some("Display P3: stored losslessly"));
        let parsed = parse(&bytes);
        let encoding = format!("{:?}", parsed.image_header().metadata.colour_encoding);
        assert!(
            encoding.contains("P3"),
            "the header must declare P3: {encoding}"
        );
        // The samples are the source's own P3 samples: nothing was converted
        // to sRGB, so nothing outside sRGB could have been clipped.
        for (got, want) in decoded_samples(&parsed).iter().zip(&original) {
            assert!((got * 255.0 - f32::from(*want)).abs() < 0.01);
        }
    }

    #[test]
    fn source_fidelity_a_lossy_display_p3_file_keeps_its_original() {
        let image = RgbImage::from_fn(32, 32, |x, y| Rgb([(x * 8) as u8, (y * 8) as u8, 200]));
        let mut jpeg = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90);
        encoder
            .set_icc_profile(
                moxcms::ColorProfile::new_display_p3()
                    .encode()
                    .expect("icc"),
            )
            .expect("jpeg carries a profile");
        encoder
            .write_image(image.as_raw(), 32, 32, image::ExtendedColorType::Rgb8)
            .expect("jpeg");
        let source = load(&jpeg).expect("jpeg must decode");
        assert!(source.lossy);
        match encode(source.clone(), &request(OutputFormat::Jxl, 60.0)).expect("plan") {
            Disposition::KeepOriginal(reason) => assert!(reason.contains("Display P3"), "{reason}"),
            other => panic!("a lossy P3 file must not balloon into lossless, got {other:?}"),
        }
        // Asked for lossless outright, it is encoded and declared.
        let (bytes, _) = jxl(encode(source, &request(OutputFormat::Jxl, 100.0)).expect("jxl"));
        let encoding = format!(
            "{:?}",
            parse(&bytes).image_header().metadata.colour_encoding
        );
        assert!(encoding.contains("P3"), "{encoding}");
    }

    #[test]
    fn source_fidelity_a_gamut_the_encoder_cannot_declare_keeps_the_original() {
        let adobe = moxcms::ColorProfile::new_adobe_rgb();
        let png = png_with_profile(&adobe);
        let source = load(&png).expect("png must decode");
        match encode(source.clone(), &request(OutputFormat::Jxl, 60.0)).expect("plan") {
            Disposition::KeepOriginal(reason) => assert!(reason.contains("wider than sRGB")),
            other => panic!("Adobe RGB must not be clipped into sRGB, got {other:?}"),
        }
        // Formats that carry a profile keep the samples and the profile.
        let Disposition::Encoded { bytes, .. } =
            encode(source.clone(), &request(OutputFormat::Png, 90.0)).expect("png")
        else {
            panic!("png carries any RGB profile");
        };
        let back = load(&bytes).expect("round trip");
        assert_eq!(back.samples, source.samples);
        assert_eq!(classify(back.meta.icc.as_deref()), Gamut::Wide);
    }

    #[test]
    fn source_fidelity_a_profile_inside_srgb_is_converted_at_its_own_depth() {
        let mut linear = moxcms::ColorProfile::new_srgb();
        let curve = Some(moxcms::ToneReprCurve::Lut(Vec::new()));
        (linear.red_trc, linear.green_trc, linear.blue_trc) = (curve.clone(), curve.clone(), curve);
        linear.cicp = None;
        let icc = linear.encode().expect("icc");
        // Linear mid-grey is sRGB 0.735: the conversion must move it there.
        let mut wide = Samples::Rgb16(vec![32_768; 3 * 4]);
        assert!(convert_to_srgb(&mut wide, &icc));
        let Samples::Rgb16(converted) = &wide else {
            panic!("depth must not change");
        };
        for &sample in converted {
            assert!((i32::from(sample) - 48_190).abs() < 200, "{sample}");
        }
        let mut with_alpha = Samples::Rgba8(vec![128, 128, 128, 77]);
        assert!(convert_to_srgb(&mut with_alpha, &icc));
        let Samples::Rgba8(converted) = &with_alpha else {
            panic!("channels must not change");
        };
        assert_eq!(converted[3], 77, "alpha passes through");
        assert!(
            (i32::from(converted[0]) - 188).abs() <= 2,
            "{}",
            converted[0]
        );
    }

    #[test]
    fn source_fidelity_auto_levels_work_at_the_source_depth_and_spare_alpha() {
        let mut wide = Samples::Rgba16(
            (0..64u16)
                .flat_map(|i| [10_000 + i * 300, 12_000 + i * 200, 9_000 + i * 100, 1_234])
                .collect(),
        );
        auto_levels(&mut wide);
        let Samples::Rgba16(stretched) = wide else {
            panic!("depth and channels must not change");
        };
        assert!(stretched.chunks_exact(4).all(|px| px[3] == 1_234));
        let reds: Vec<u16> = stretched.chunks_exact(4).map(|px| px[0]).collect();
        assert_eq!(reds.first(), Some(&0));
        assert_eq!(reds.last(), Some(&u16::MAX));
        assert!(reds.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn source_fidelity_lossy_and_lossless_webp_are_told_apart() {
        let image = RgbImage::from_fn(16, 16, |x, y| Rgb([x as u8, y as u8, 3]));
        let lossless = file_bytes(&DynamicImage::ImageRgb8(image), ImageFormat::WebP);
        assert!(!webp_is_lossy(&lossless), "`image` writes lossless WebP");
        let mut lossy = b"RIFF\x14\0\0\0WEBPVP8 \x08\0\0\0".to_vec();
        lossy.extend_from_slice(&[0; 8]);
        assert!(webp_is_lossy(&lossy));
        let mut extended = b"RIFF\x26\0\0\0WEBPVP8X\x0a\0\0\0".to_vec();
        extended.extend_from_slice(&[0; 10]);
        extended.extend_from_slice(b"VP8 \x04\0\0\0\0\0\0\0");
        assert!(webp_is_lossy(&extended));
        assert!(!webp_is_lossy(b"RIFF"));
    }
}
