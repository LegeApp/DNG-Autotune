//! Deterministic automatic RAW developer: a library, the `raw-autotune`
//! command and the `raw-autotune-gui` front end, writing JPEG, 16-bit TIFF,
//! 16-bit PNG or JPEG XL.
//!
//! # The supported surface
//!
//! Everything a caller needs is re-exported here; treat the modules as
//! implementation detail unless you are writing a probe.
//!
//! * [`RunOptions`] — every setting, with the unattended archive profile as
//!   [`Default`]. Serializes to JSON for presets; [`RunOptions::validate`]
//!   says what is wrong before anything is decoded.
//!   [`run_options_from_args`] builds one from command-line flags.
//! * [`process_file`] — develop one RAW to a file in any [`OutputFormat`].
//! * [`run_batch`] / [`run_jobs`] — develop many, with the command line's
//!   memory planning and summary, progress [`BatchEvent`]s and a
//!   [`CancelToken`].
//! * [`render_file`] / [`render_file_rgb16`] — develop into memory, with the
//!   EXIF and ICC an encoder needs, and write nothing.
//! * [`encode_jxl`] — the JPEG XL encoder the writer uses, on your own pixels;
//!   [`encode_jxl_pixels`] for greyscale, alpha, or a declared wide-gamut space.
//!
//! Decoder panics are caught at every entry point and returned as errors.
//!
//! ```no_run
//! use raw_autotune::{process_file, OutputFormat, OutputTarget, RunOptions};
//!
//! let mut options = RunOptions::default();
//! options.format = OutputFormat::Jxl;
//! options.jxl.quality = 95;
//! let report = process_file("DSC0001.ARW", OutputTarget::File("DSC0001.jxl".into()), &options)?;
//! println!("{} -> exposure {:+.2} EV", report.camera, report.exposure_ev);
//! # anyhow::Ok(())
//! ```
//!
//! The crate is also a library so the `probe-*` examples exercise the same
//! decode path the binary does. That matters: several supported files are
//! only decoded correctly because of the repairs in [`redecode`], and a debug
//! tool that called Rawler directly would report on data the program never
//! actually uses.

pub mod analyze;
pub mod api;
pub mod batch;
pub mod chroma;
pub mod cli;
pub mod color;
pub mod demosaic;
pub mod dngcolor;
pub mod encoder_hints;
pub mod files;
pub mod highlight;
pub mod history;
pub mod hotpixels;
pub mod huesatmap;
pub mod illuminant;
pub mod lens;
pub mod levels;
pub mod ljpeg;
pub mod localtone;
pub mod luma;
pub mod memory;
pub mod metadata;
pub mod metrics;
pub mod noise;
pub mod noiseprofile;
pub mod oklab;
pub mod orientation;
pub mod output;
pub mod phone;
pub mod pipeline;
pub mod preview;
pub mod raw_highlight;
pub mod redecode;
pub mod reference;
pub mod rescale;
pub mod scene;
pub mod sharpen;
pub mod shotinfo;
pub mod synthetic;
pub mod tone;
pub mod types;
pub mod video;
pub mod whitebalance;

use anyhow::Result;
use rawler::RawImage;
use std::path::{Path, PathBuf};

pub use api::{
    PixelFormat, RenderOptions, RenderedImage, RenderedRgb16Image, render_file, render_file_rgb16,
};
pub use batch::{BatchEvent, BatchOutcome, CancelToken, run_batch, run_jobs};
pub use cli::run_options_from_args;
pub use files::{is_supported_raw, is_supported_raw_extension};
pub use metadata::{
    JxlColorSpace, JxlPixels, encode_jxl, encode_jxl_pixels, encode_jxl_pixels_at_depth,
    jxl_requires_lossless,
};
pub use types::{
    BatchSummary, InputJob, JpegSettings, JpegSubsampling, JxlFallback, JxlSettings, JxlSpeed,
    OutputFormat, Preset, ProcessReport, RunOptions,
};

/// Where [`process_file`] writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    /// Into this directory, named as the command line names it:
    /// `<stem>_<preset>.<ext>`.
    Dir(PathBuf),
    /// To exactly this path. The extension is not checked against the format.
    File(PathBuf),
}

/// Develop one RAW file and write it, as one file of a batch would be.
///
/// `options.output_dir` is ignored in favour of `target`; everything else in
/// `options` applies, including `overwrite` (an existing output is skipped and
/// reported with `skipped: true` unless it is set), `write_sidecar`,
/// `emit_baseline` and `dry_run`. Validates `options` first and loads the
/// bundled table a [`Preset::Vivid`] run needs. A decoder panic is returned as
/// an error.
pub fn process_file(
    input: impl AsRef<Path>,
    target: OutputTarget,
    options: &RunOptions,
) -> Result<ProcessReport> {
    let input = input.as_ref();
    anyhow::ensure!(input.is_file(), "input is not a file: {}", input.display());
    anyhow::ensure!(
        is_supported_raw(input),
        "unsupported or unrecognized RAW extension: {}",
        input.display()
    );
    let mut options = options.clone();
    options.resolve_preset_tables()?;
    options.validate()?;
    let job = match target {
        OutputTarget::Dir(dir) => {
            options.output_dir = dir;
            InputJob::new(input)
        }
        OutputTarget::File(path) => InputJob::with_output(input, path),
    };
    pipeline::process_job(&job, &options, None)
}

/// Apply every correction the develop path depends on to an already-decoded image.
///
/// Kept separate from [`decode_corrected`] so the renderer can record the file's
/// original metadata before anything is reconciled, without decoding twice.
pub fn apply_corrections(path: &Path, raw: &mut RawImage) -> Result<redecode::FileReport> {
    let mut report = redecode::inspect_and_repair(path, raw)?;
    redecode::ensure_developable(raw)?;
    report.notes.extend(levels::prepare_levels(raw)?);
    Ok(report)
}

/// Decode a RAW file and apply every correction the develop path depends on.
///
/// This is what the debug examples use, so that what a probe reports is what
/// the renderer sees.
pub fn decode_corrected(path: &Path) -> Result<(RawImage, redecode::FileReport)> {
    let mut raw = rawler::decode_file(path)?;
    let report = apply_corrections(path, &mut raw)?;
    Ok((raw, report))
}
