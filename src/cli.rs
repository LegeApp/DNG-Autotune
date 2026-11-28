use crate::color::{RawColorPath, WorkingSpace};
use crate::demosaic::DemosaicMethod;
use crate::lens::LensCorrectionMode;
use crate::memory::JobCount;
use crate::raw_highlight::HighlightMethod;
use crate::reference::ReferenceSource;
use crate::rescale::SubBlack;
use crate::types::{
    BUNDLE_HDR_STRENGTH, BUNDLE_LOCAL_TONE_STRENGTH, FeatureBundle, JpegSettings, JpegSubsampling,
    JxlFallback, JxlSettings, JxlSpeed, OutputFormat, Preset, RunOptions,
};
use anyhow::{Context, Result, ensure};
use clap::Parser;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "raw-autotune",
    version,
    about = "Batch-develop camera RAW files with a deterministic automatic tone controller",
    long_about = None
)]
pub struct Cli {
    /// One or more RAW files or directories.
    #[arg(value_name = "INPUT", required = true)]
    pub inputs: Vec<PathBuf>,

    /// Destination directory.
    #[arg(short, long, value_name = "DIR", default_value = "raw-autotune-output")]
    pub output: PathBuf,

    /// Output image format.
    #[arg(long, value_enum, default_value = "jpeg")]
    pub format: OutputFormat,

    /// Tone look: contrast, saturation, vibrance, highlight shoulder.
    /// This does not turn operators on or off; see `--bundle`.
    #[arg(long, value_enum, default_value = "auto")]
    pub preset: Preset,

    /// Feature grouping. Orthogonal to `--preset`. `archive` is the unattended
    /// default (no extra operators). `survey` turns on observational models
    /// without changing pixels. `hdr` and `local-tone` are the experimental
    /// range compressors Slice 8 left opt-in; they are mutually exclusive.
    #[arg(long, value_enum, default_value = "archive")]
    pub bundle: FeatureBundle,

    /// Manual EV offset added after automatic exposure estimation.
    #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
    pub exposure_bias: f32,

    /// Number of RAW files held and processed concurrently, or `auto` to choose
    /// from the memory the machine has free and the size of the largest input.
    /// A numeric request is still capped by the memory-safety ceiling.
    /// Per-image stages use all CPU cores whatever this is set to, and the
    /// rendered output never depends on it.
    #[arg(short = 'j', long, value_name = "N|auto", default_value_t = JobCount::Auto)]
    pub jobs: JobCount,

    /// Replace existing output files instead of skipping them.
    #[arg(long)]
    pub overwrite: bool,

    /// Also emit a simple clipped-and-sRGB baseline render for comparison.
    #[arg(long, alias = "emit-neutral")]
    pub emit_baseline: bool,

    /// Write a JSON analysis/parameter sidecar next to every image. The
    /// automatic archive profile writes one batch summary instead.
    #[arg(long)]
    pub sidecar: bool,

    /// Deprecated compatibility spelling. Sidecars are already off by default.
    #[arg(long, hide = true, conflicts_with = "sidecar")]
    pub no_sidecar: bool,

    /// JPEG quality from 1 to 100.
    #[arg(long, default_value_t = 95)]
    pub jpeg_quality: u8,

    /// Emit a progressive JPEG instead of a baseline one. Smaller files, slower
    /// to encode and decode. Only affects `--format jpeg`.
    #[arg(long)]
    pub jpeg_progressive: bool,

    /// Keep JPEG Huffman optimization disabled. The automatic archive profile
    /// enables it because it changes file size, not pixels.
    #[arg(long)]
    pub no_jpeg_optimize: bool,

    /// JPEG chroma subsampling. `auto` uses 4:4:4 at quality >= 90 and 4:2:0
    /// below it. Only affects `--format jpeg`.
    #[arg(long, value_enum, default_value = "444")]
    pub jpeg_subsampling: JpegSubsampling,

    /// JPEG XL minimum SSIMULACRA2 score, 1 to 100. 100 is mathematically
    /// lossless (Modular); anything lower is lossy VarDCT verified against the
    /// floor. Only affects `--format jxl`.
    #[arg(long, value_name = "SCORE", default_value_t = JxlSettings::archive().quality)]
    pub jxl_quality: u8,

    /// JPEG XL lossy search budget. Only affects `--format jxl` below quality 100.
    #[arg(long, value_enum, default_value = "balanced")]
    pub jxl_speed: JxlSpeed,

    /// JPEG XL lossless Modular effort, 1 (fastest) to 9 (densest). Used at
    /// `--jxl-quality 100` and by `--jxl-fallback lossless`.
    #[arg(long, value_name = "1-9", default_value_t = JxlSettings::archive().lossless_effort)]
    pub jxl_lossless_effort: u8,

    /// JPEG XL bits per sample: 16 keeps the full render, 8 matches JPEG.
    #[arg(long, value_name = "8|16", default_value_t = JxlSettings::archive().bit_depth)]
    pub jxl_bit_depth: u8,

    /// What a lossy JPEG XL encode does when the SSIMULACRA2 floor cannot be
    /// verified: write the best stream it found, write lossless instead, or
    /// fail the file.
    #[arg(long, value_enum, default_value = "best-effort")]
    pub jxl_fallback: JxlFallback,

    /// Approximate maximum number of pixels sampled for global analysis.
    #[arg(long, default_value_t = 250_000)]
    pub max_samples: usize,

    /// Do not recurse into subdirectories.
    #[arg(long)]
    pub no_recursive: bool,

    /// Recurse into subdirectories of each input folder. The default; the flag
    /// exists so a script can say so explicitly.
    #[arg(long, conflicts_with = "no_recursive")]
    pub recursive: bool,

    /// Decode and analyze but write no images or sidecars.
    #[arg(long)]
    pub dry_run: bool,

    /// Strength of the local multi-illuminant white balance, 0 to 1.
    /// Off by default: it neutralizes colour casts that are often intentional.
    /// Only acts on frames where two or more distinct illuminants are found.
    #[arg(long, value_name = "STRENGTH", default_value_t = 0.0)]
    pub local_white_balance: f32,

    /// Full-resolution local tone adaptation strength, 0 to 1.
    /// Off by default. Memory intensive, but it peaks below the chroma-denoise
    /// stage that --jobs auto already budgets for, so it needs no lower --jobs.
    #[arg(
        long,
        value_name = "STRENGTH",
        default_value_t = 0.0,
        allow_hyphen_values = true
    )]
    pub local_tone: f32,

    /// HDR-like single-frame local tone, 0 to 1. Off by default. Edge-aware
    /// base/detail split in log luminance: compresses the broad sky/ground range
    /// while keeping local contrast, one scalar gain per pixel. Not wired into
    /// the automatic profile yet; mutually exclusive with --local-tone.
    #[arg(
        long,
        value_name = "STRENGTH",
        default_value_t = 0.0,
        allow_hyphen_values = true
    )]
    pub hdr: f32,

    /// Take the exposure target from the camera's own embedded preview, 0 to 1.
    /// Automatic when omitted: full strength on files carrying a real preview,
    /// and inert on files carrying only a thumbnail. Pass 0 to disable it.
    #[arg(long, value_name = "STRENGTH")]
    pub preview_exposure: Option<f32>,

    /// Ignore the camera's embedded preview entirely and let the controller
    /// decide exposure on its own. Equivalent to --preview-exposure 0, named for
    /// what it is for: the independent-Auto column of the scorecard, which
    /// measures this program's own judgement rather than its ability to follow
    /// the vendor's.
    #[arg(long, conflicts_with = "preview_exposure")]
    pub no_preview: bool,

    /// Which colour conversion to develop through.
    ///
    /// `owned` is the default since 0.1.18: it uses the same matrix composition
    /// Rawler does but discards nothing. `rawler` is Rawler's `Calibrate`, which
    /// clips out-of-gamut channels to zero and replaces every pixel above 1.0
    /// with a colour/norm average, rewriting most of the highlight range of most
    /// frames before this program sees it. It is kept as the control arm of the
    /// A/B, and for reproducing pre-0.1.18 output.
    ///
    /// The flip was made on the scorecard, as `docs/REVIEW-2026-07-30.md` required:
    /// `owned` beats `rawler` on local detail (84 frames better, 24 worse) and on
    /// hue against the camera (a median 0.9 degrees closer over the 30 most
    /// out-of-gamut frames), ties on crushed shadows, and loses only on
    /// `luminance_entropy` — by a median of four millionths of a bit, on a metric
    /// this project has twice recorded as not validly one-directional.
    #[arg(long, value_enum, default_value = "owned")]
    pub raw_color_path: RawColorPath,

    /// Linear RGB space the owned colour path works in. Ignored by
    /// --raw-color-path rawler, which is hardcoded to sRGB primaries.
    ///
    /// `srgb` keeps the owned path a controlled comparison against Rawler.
    /// `rec2020` is wide enough to hold essentially every real camera colour, so
    /// the intermediate stages see far fewer out-of-gamut channels.
    #[arg(long, value_enum, default_value = "srgb")]
    pub working_space: WorkingSpace,

    /// What the owned colour path does with sensor samples below the black level.
    ///
    /// `preserve` is the default. `clip` zeroes sub-black but is otherwise
    /// correct; `rawler-compat` additionally reproduces `RawImage::apply_scaling`
    /// bit for bit, defects included, and exists as the control arm that proved the
    /// port faithful. Hidden because the last two are diagnostics, not settings.
    ///
    /// **Why `preserve` won, and why the metrics said otherwise.** Clipping
    /// sub-black rectifies the sensor noise floor, which lifts each channel's mean
    /// above true black. White balance then multiplies that pedestal unequally — on
    /// an A7C, red by about 2.3 and blue by 1.6 against green at 1.0 — so the
    /// shadows acquire a **magenta cast**. It is plainly visible on a night frame
    /// with 28% sub-black samples: the whole lower half of the image is tinted, and
    /// the darkest crop is a field of magenta speckle. Under `preserve` the noise
    /// stays symmetric about zero, averages neutral, and the cast is simply gone.
    ///
    /// The scorecard argued against this. `crushed_fraction` gets *worse* on 18 of
    /// 108 frames, and `mean_level` falls by up to 14. Both are real and both are
    /// the metric describing the fix rather than a defect: what turns black is
    /// noise that carried no detail, and it previously turned into coloured haze
    /// instead. Structure is unchanged — rock and foliage texture survive the switch
    /// intact. This is the case `docs/PLAN.md` means by "read the number, then open
    /// the pair".
    #[arg(long, value_enum, default_value = "preserve", hide = true)]
    pub sub_black: SubBlack,

    /// Write the scene-linear intermediate at each pipeline stage into DIR, as
    /// plain sRGB-encoded PNGs with no tone curve applied. Diagnostic only; it
    /// never changes what is rendered.
    #[arg(long, value_name = "DIR")]
    pub dump_stages: Option<PathBuf>,

    /// Write the 512-px semantic proxy (content region only, the exact pixels
    /// scene models see) as an sRGB PNG per file. Requires --semantic.
    /// Diagnostic only; it never changes what is rendered.
    #[arg(long, value_name = "DIR")]
    pub dump_scene_proxy: Option<PathBuf>,

    /// Run optional scene perception and record masks/region evidence without
    /// changing exposure, tone, colour, or output pixels.
    #[arg(long)]
    pub semantic: bool,

    /// Experimental full-resolution, mask-weighted sky highlight luminance
    /// compression. 0 is off; 1 allows at most the reported EV cap. The global
    /// exposure controller and scene chromaticity remain unchanged.
    #[arg(
        long,
        value_name = "0..1",
        default_value_t = 0.0,
        requires = "semantic"
    )]
    pub semantic_sky_highlights: f32,

    /// Experimental mask-gated reduction of measured positive Oklab `a`
    /// (magenta) in bright/reconstructed sky. This is not white balance: the
    /// semantic label supplies only the spatial feather, luminance and the
    /// blue/yellow ratio are preserved, and 0 is off.
    #[arg(
        long,
        value_name = "0..1",
        default_value_t = 0.0,
        requires = "semantic"
    )]
    pub semantic_sky_chroma: f32,

    /// Run the YuNet face detector as part of `--semantic`. Off by default: it
    /// returned zero faces over the whole 74-image corpus and nothing consumes
    /// its mask, so it spent an ONNX session per frame writing an empty plane.
    /// The `Face` mask stays present and blank either way.
    #[arg(long, requires = "semantic")]
    pub semantic_faces: bool,

    /// Directory containing the prepared ONNX graph pack. Used by --semantic
    /// and by --illuminant, so the constraint that one of them be on is
    /// checked in `validate` rather than declared as a clap `requires`.
    #[arg(long, value_name = "DIR")]
    pub semantic_model_dir: Option<PathBuf>,

    /// Run the C5 illuminant estimator and record the camera-space illuminant,
    /// its CIE xy, correlated colour temperature and Duv in the sidecar. Purely
    /// observational: it changes no exposure, tone, colour or output pixel, and
    /// with it off every sidecar is byte-identical. The graph is looked up in
    /// --semantic-model-dir (default `models/artifacts`).
    #[arg(long)]
    pub illuminant: bool,

    /// Run the CamSDD scene classifier on the analysis proxy and record its
    /// 30-class probabilities plus the fused scene-lighting verdict (backlit /
    /// indoor / night / macro with their corroboration signals) in the
    /// sidecar. Purely observational: it changes no exposure, tone, colour or
    /// output pixel, and with it off every sidecar is byte-identical. The
    /// graph is looked up in --semantic-model-dir (default `models/artifacts`).
    #[arg(long)]
    pub scene_classify: bool,

    /// Do not copy the source EXIF or embed an sRGB ICC profile in the output.
    /// The pixels are unaffected either way; this only strips the tags, which
    /// leaves a photo library with no capture date, camera or lens to show.
    #[arg(long)]
    pub no_metadata: bool,

    /// Scan the inputs, write a pooled sensor-noise profile to this path, and
    /// stop. Writes no images and never touches the output directory.
    #[arg(long, value_name = "FILE")]
    pub noise_scan: Option<PathBuf>,

    /// Use a noise profile written by --noise-scan. Pools each frame's noise
    /// floor with others of the same camera and ISO, without an extra pass.
    #[arg(long, value_name = "FILE")]
    pub noise_profile: Option<PathBuf>,

    /// Build a noise profile from this batch before processing it. Costs one
    /// extra decode per file and makes output depend on the batch composition;
    /// --noise-profile is reproducible and preferred.
    #[arg(long)]
    pub pool_noise: bool,

    /// Write a machine-readable JSON report for the whole run to this path.
    /// Works with --dry-run, which is the fast way to survey a large batch.
    #[arg(long, value_name = "FILE")]
    pub summary: Option<PathBuf>,

    /// Measure each render against the camera's own JPEG of the same capture
    /// and report the difference. Pairs by filename stem with a JPEG sitting
    /// next to the RAW. Measurement only: it never changes what is rendered.
    #[arg(long)]
    pub reference: bool,

    /// Look for the camera JPEGs in DIR rather than next to each RAW.
    /// Implies --reference.
    #[arg(long, value_name = "DIR")]
    pub reference_dir: Option<PathBuf>,

    /// Multiply the automatic chroma-noise-reduction strength. 1.0 is the
    /// automatic decision, which is inert on clean frames; 0 disables it.
    #[arg(long, value_name = "SCALE", default_value_t = 1.0)]
    pub chroma_denoise: f32,

    /// Multiply the automatic luma-noise-reduction strength. 1.0 is the
    /// automatic decision, which is inert on clean frames; 0 disables it. The
    /// luminance denoiser only engages on frames noisy enough to need it
    /// (roughly ISO 1600 and up), so a clean frame renders identically either
    /// way.
    #[arg(long, value_name = "SCALE", default_value_t = 1.0)]
    pub luma_denoise: f32,

    /// Multiply the automatic night tone map, 0 to 1. 1.0 is the automatic
    /// decision: an edge-aware single-frame local tone map is applied only to
    /// frames the raw statistics detect as low-light/night, compressing bright
    /// light sources and locally lifting shadows without globally raising the
    /// exposure. 0 disables it, leaving every frame byte-identical to a run
    /// without the feature. Ignored when --hdr or --local-tone is set
    /// explicitly, which take precedence.
    #[arg(long, value_name = "SCALE", default_value_t = 1.0)]
    pub night_tone: f32,

    /// Multiply the automatic output-sharpening amount. 1.0 is the automatic
    /// decision, which fades out on noisy frames; 0 disables it.
    #[arg(long, value_name = "SCALE", default_value_t = 1.0)]
    pub sharpen: f32,

    /// Bayer demosaic policy. Auto keeps mature PPG for textured/noisy mosaics
    /// and uses owned RCD/AMaZE-class interpolation only behind strict guards.
    #[arg(long, value_enum, default_value = "auto")]
    pub demosaic: DemosaicMethod,

    /// Multiply the preset's saturation. 1.0 leaves every preset exactly as
    /// tuned; this exists so the chroma path can be swept against a corpus of
    /// RAW+JPEG pairs, the way --exposure-bias offsets the automatic exposure.
    #[arg(long, value_name = "FACTOR", default_value_t = 1.0)]
    pub saturation_scale: f32,

    /// Multiply the tone curve's highlight exponent. 1.0 leaves every preset
    /// exactly as tuned. Above 1.0 places bright regions higher on the curve
    /// without moving middle grey, the black point or the shadows, so a sky
    /// brightens and reaches the highlight-desaturation shoulder while the
    /// ground stays put. This is the sweep knob for the one documented
    /// divergence from the camera's own rendering (docs/STATUS.md: the camera
    /// desaturates its shoulder hard and this program deliberately does not) —
    /// a taste decision that belongs to whoever is grading the corpus.
    #[arg(long, value_name = "FACTOR", default_value_t = 1.0)]
    pub highlight_contrast: f32,

    /// Compression-aware highlight color/luminance ratio exponent, 0 to 1.
    /// 1 preserves the existing rendering. Values below 1 are experimental;
    /// the display-adaptive paper used 0.6.
    #[arg(long, value_name = "EXPONENT", default_value_t = 1.0)]
    pub highlight_color_ratio_exponent: f32,

    /// Suppress hot and dead pixels on the CFA mosaic before demosaic, 0 to 1.
    /// Defaults to a conservative automatic strength. A single stuck
    /// photosite becomes a coloured speck the
    /// demosaic then smears, so it is cheaper to kill before interpolation.
    /// Owned colour path only (the default); ignored with --raw-color-path rawler.
    #[arg(long, value_name = "STRENGTH", default_value_t = 0.5)]
    pub hot_pixels: f32,

    /// Reconstruct clipped highlights from their surviving channels, 0 to 1.
    /// The automatic harmonic estimator requires full strength. Rebuilds a channel that saturated before the others so a
    /// partially-blown highlight renders neutral instead of tinted. Owned colour
    /// path only (the default); ignored with --raw-color-path rawler.
    #[arg(long, value_name = "STRENGTH", default_value_t = 1.0)]
    pub highlight_reconstruction: f32,

    /// Highlight estimator. Harmonic is the automatic first-principles path;
    /// every spatial method requires `--highlight-reconstruction 1`.
    #[arg(long, value_enum, default_value = "harmonic")]
    pub highlight_method: HighlightMethod,

    /// Fraction of clipped CFA sites below which a spatial highlight estimator
    /// is skipped and the frame develops on the post-demosaic `current`
    /// estimator instead. The spatial solvers cost about 8 s and 1.05 GB on a
    /// 24 MP frame whether or not anything is clipped, so this is what keeps an
    /// unclipped archive batch cheap. Pass `0` to always solve.
    #[arg(long, value_name = "FRACTION",
          default_value_t = crate::raw_highlight::DEFAULT_SPATIAL_CLIPPED_FLOOR)]
    pub spatial_highlight_floor: f32,

    /// Compatibility spelling: the DNG matrix-profile path is already automatic.
    #[arg(long, conflicts_with = "no_dng_color", hide = true)]
    pub dng_color: bool,

    /// Disable the automatic DNG matrix-profile path.
    #[arg(long, conflicts_with = "dng_color")]
    pub no_dng_color: bool,

    /// Develop through a DCP's own calibration: its ColorMatrix/ForwardMatrix
    /// build the conversion and its HueSatMap corrects the residual, with the
    /// scene CCT interpolating the profile's two calibration illuminants. Off
    /// by default and not part of the automatic profile. A profile whose
    /// `UniqueCameraModel` is not this camera is declined with a warning and
    /// the frame renders as if the flag were absent, because a calibration for
    /// one sensor is not a milder version of the right thing on another.
    /// Strength 0 is an exact no-op even when a path is given. Adobe DCP
    /// contents must not be passed here; a public-domain ART/RawTherapee
    /// ILCE-7C profile lives at `profiles/SONY_ILCE-7C.dcp`.
    #[arg(long, value_name = "DCP")]
    pub hue_sat_map: Option<PathBuf>,

    /// Blend of `--hue-sat-map`, 0 to 1. Ignored when no DCP is given.
    /// Default 1 when a path is given.
    #[arg(long, value_name = "STRENGTH", default_value_t = 1.0)]
    pub hue_sat_map_strength: f32,

    /// Post-demosaic lens correction. `embedded` preserves the unattended
    /// DNG-only policy; `profile-exact` opts into the pinned Lensfun database
    /// when no embedded warp exists; `off` disables correction.
    #[arg(long, value_enum, default_value = "embedded")]
    pub lens_correction: LensCorrectionMode,

    /// Compatibility alias for `--lens-correction off`.
    #[arg(long, conflicts_with = "lens_correction")]
    pub no_lens_correction: bool,

    /// Do not write the automatic batch summary. `--summary FILE` still
    /// chooses a custom path.
    #[arg(long, conflicts_with = "summary")]
    pub no_summary: bool,

    /// Neither read nor write the encode history: the per-user record of
    /// which sources were encoded before, when and to where. Without it
    /// every encode is recorded and a source encoded before (under any name
    /// or path) gets a note. Output is the same either way.
    #[arg(long, conflicts_with = "skip_encoded")]
    pub no_history: bool,

    /// Skip sources whose content was encoded before, by this command or
    /// the GUI, printing the earlier date and output path.
    #[arg(long)]
    pub skip_encoded: bool,

    /// Report on the videos among the inputs instead of developing anything:
    /// one line per video (efficient, worth re-encoding, or unanalysed, with
    /// the measurement that decided) and a summary. Measures with `ffprobe`
    /// from PATH; never encodes, and writes no images or sidecars. Without
    /// ffprobe every video is reported unanalysed. `--no-recursive` applies.
    #[arg(long)]
    pub video_report: bool,

    /// Also write the video report as JSON to FILE. Implies --video-report.
    #[arg(long, value_name = "FILE")]
    pub video_report_json: Option<PathBuf>,
}

impl Cli {
    /// Whether this invocation asks for the video report
    /// (`--video-report` or `--video-report-json`) rather than a develop run.
    #[must_use]
    pub fn wants_video_report(&self) -> bool {
        self.video_report || self.video_report_json.is_some()
    }

    /// Existing library-facing conversion. The selected estimator is retained
    /// in `RunOptions`, so automatic and explicitly configured callers agree.
    pub fn into_options(self) -> Result<(Vec<PathBuf>, RunOptions)> {
        let (inputs, options, _) = self.into_pipeline_options()?;
        Ok((inputs, options))
    }

    /// Convert CLI arguments, retaining the internal estimator selector used
    /// by the binary's batch entry point.
    pub fn into_pipeline_options(self) -> Result<(Vec<PathBuf>, RunOptions, HighlightMethod)> {
        // Range checks live in `RunOptions::validate`, called at the end, so
        // the CLI, the in-memory API and the batch API reject exactly the same
        // things. What stays here is about the arguments themselves.
        let (semantic, illuminant, scene_classify, hdr, local_tone) = expand_bundle(
            self.bundle,
            self.semantic,
            self.illuminant,
            self.scene_classify,
            self.hdr,
            self.local_tone,
        );
        ensure!(
            self.semantic_model_dir.is_none() || semantic || illuminant || scene_classify,
            "--semantic-model-dir requires --semantic, --illuminant or --scene-classify"
        );

        let reference = match self.reference_dir {
            Some(directory) => ReferenceSource::Directory(directory),
            None if self.reference => ReferenceSource::Sibling,
            None => ReferenceSource::Disabled,
        };

        let output_dir = self.output;
        let summary_path = if self.no_summary {
            None
        } else {
            Some(
                self.summary
                    .unwrap_or_else(|| output_dir.join("summary.json")),
            )
        };

        let inputs = self
            .inputs
            .into_iter()
            .map(|path| {
                if path.exists() {
                    Ok(path)
                } else {
                    Err(anyhow::anyhow!("input does not exist: {}", path.display()))
                }
            })
            .collect::<Result<Vec<_>>>()
            .context("invalid input path")?;

        let mut options = RunOptions::automatic(output_dir);
        options.format = self.format;
        options.preset = self.preset;
        options.exposure_bias_ev = self.exposure_bias;
        options.jobs = self.jobs;
        options.overwrite = self.overwrite;
        options.emit_baseline = self.emit_baseline;
        options.write_sidecar = self.sidecar && !self.no_sidecar;
        options.jpeg = JpegSettings {
            quality: self.jpeg_quality,
            progressive: self.jpeg_progressive,
            optimized_huffman: !self.no_jpeg_optimize,
            subsampling: self.jpeg_subsampling,
        };
        options.jxl = JxlSettings {
            quality: self.jxl_quality,
            speed: self.jxl_speed,
            lossless_effort: self.jxl_lossless_effort,
            bit_depth: self.jxl_bit_depth,
            fallback: self.jxl_fallback,
        };
        options.max_samples = self.max_samples;
        options.recursive = !self.no_recursive;
        options.dry_run = self.dry_run;
        options.local_white_balance = self.local_white_balance;
        options.local_tone = local_tone;
        options.hdr = hdr;
        // `--no-preview` is the same decision as `--preview-exposure 0`;
        // clap rejects passing both, so this cannot silently override a
        // strength the user asked for.
        options.preview_exposure = if self.no_preview {
            Some(0.0)
        } else {
            self.preview_exposure
        };
        options.raw_color_path = self.raw_color_path;
        options.working_space = self.working_space;
        options.sub_black = self.sub_black;
        options.dump_stages = self.dump_stages;
        options.dump_scene_proxy = self.dump_scene_proxy;
        options.semantic = semantic;
        options.semantic_sky_highlights = self.semantic_sky_highlights;
        options.semantic_sky_chroma = self.semantic_sky_chroma;
        options.semantic_faces = self.semantic_faces;
        if let Some(directory) = self.semantic_model_dir {
            options.semantic_model_dir = directory;
        }
        options.illuminant = illuminant;
        options.scene_classify = scene_classify;
        options.write_metadata = !self.no_metadata;
        options.noise_scan = self.noise_scan;
        options.noise_profile = self.noise_profile;
        options.pool_noise = self.pool_noise;
        options.summary_path = summary_path;
        options.reference = reference;
        options.saturation_scale = self.saturation_scale;
        options.highlight_contrast = self.highlight_contrast;
        options.highlight_color_ratio_exponent = self.highlight_color_ratio_exponent;
        options.chroma_denoise = self.chroma_denoise;
        options.luma_denoise = self.luma_denoise;
        options.night_tone = self.night_tone;
        options.sharpen = self.sharpen;
        options.demosaic = self.demosaic;
        options.hot_pixels = self.hot_pixels;
        options.highlight_reconstruction = self.highlight_reconstruction;
        options.highlight_method = self.highlight_method;
        options.spatial_highlight_floor = self.spatial_highlight_floor;
        options.full_dng_color = !self.no_dng_color;
        ensure!(
            self.hue_sat_map_strength.is_finite()
                && (0.0..=1.0).contains(&self.hue_sat_map_strength),
            "--hue-sat-map-strength must be between 0 and 1"
        );
        options.hue_sat_map = match self.hue_sat_map {
            Some(path) => {
                ensure!(
                    path.is_file(),
                    "--hue-sat-map is not a file: {}",
                    path.display()
                );
                Some(std::sync::Arc::new(crate::huesatmap::HueSatMap::load(
                    &path,
                )?))
            }
            None if self.preset.wants_vivid_table() => Some(std::sync::Arc::new(
                crate::huesatmap::HueSatMap::bundled_sony_a7c()?,
            )),
            None => None,
        };
        options.hue_sat_map_strength = if options.hue_sat_map.is_some() {
            self.hue_sat_map_strength
        } else {
            0.0
        };
        options.lens_correction = if self.no_lens_correction {
            LensCorrectionMode::Off
        } else {
            self.lens_correction
        };

        options.history = crate::history::HistoryOptions {
            mode: if self.no_history {
                crate::history::HistoryMode::Off
            } else if self.skip_encoded {
                crate::history::HistoryMode::Skip
            } else {
                crate::history::HistoryMode::Note
            },
            database: None,
        };

        options.validate()?;
        Ok((inputs, options, self.highlight_method))
    }
}

/// Build [`RunOptions`] from command-line flags, without inputs: exactly what
/// `raw-autotune <INPUT> <args...>` would run with, through the same parsing,
/// bundle expansion and validation.
///
/// `args` excludes the program name and the inputs, e.g.
/// `["--format", "jxl", "--local-tone", "0.5"]`. Front ends that store
/// settings as flags (the GUI's advanced pane does) use this.
///
/// One difference from the command line: encode history is left off
/// ([`crate::history::HistoryMode::Off`]), because a front end that wants it
/// records its own encodes; set `history` on the result to have the batch do
/// it instead.
pub fn run_options_from_args<I, T>(args: I) -> Result<RunOptions>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    let argv = ["raw-autotune".into(), ".".into()]
        .into_iter()
        .chain(args.into_iter().map(Into::into))
        .collect::<Vec<std::ffi::OsString>>();
    let cli = Cli::try_parse_from(argv).map_err(|error| anyhow::anyhow!("{error}"))?;
    let (_, mut options, _) = cli.into_pipeline_options()?;
    options.history = crate::history::HistoryOptions::default();
    Ok(options)
}

/// Expand `--bundle` onto the flag values. Non-zero explicit strengths win;
/// observational flags are OR-ed on.
fn expand_bundle(
    bundle: FeatureBundle,
    semantic: bool,
    illuminant: bool,
    scene_classify: bool,
    hdr: f32,
    local_tone: f32,
) -> (bool, bool, bool, f32, f32) {
    match bundle {
        FeatureBundle::Archive => (semantic, illuminant, scene_classify, hdr, local_tone),
        FeatureBundle::Survey => (true, true, true, hdr, local_tone),
        FeatureBundle::Hdr => (
            semantic,
            illuminant,
            scene_classify,
            if hdr > 0.0 { hdr } else { BUNDLE_HDR_STRENGTH },
            local_tone,
        ),
        FeatureBundle::LocalTone => (
            semantic,
            illuminant,
            scene_classify,
            hdr,
            if local_tone > 0.0 {
                local_tone
            } else {
                BUNDLE_LOCAL_TONE_STRENGTH
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options_with_local_tone(value: &str) -> Result<(Vec<PathBuf>, RunOptions)> {
        Cli::try_parse_from(["raw-autotune", ".", "--local-tone", value])
            .unwrap()
            .into_options()
    }

    #[test]
    fn encode_history_flags_choose_the_mode_and_front_ends_get_none() {
        use crate::history::HistoryMode;
        let mode = |args: &[&str]| {
            let argv = ["raw-autotune", "."].iter().chain(args).copied();
            Cli::try_parse_from(argv)
                .unwrap()
                .into_options()
                .unwrap()
                .1
                .history
                .mode
        };
        assert_eq!(mode(&[]), HistoryMode::Note);
        assert_eq!(mode(&["--no-history"]), HistoryMode::Off);
        assert_eq!(mode(&["--skip-encoded"]), HistoryMode::Skip);
        assert!(
            Cli::try_parse_from(["raw-autotune", ".", "--no-history", "--skip-encoded"]).is_err()
        );
        // The GUI's route: it records its own encodes.
        let options = run_options_from_args(["--skip-encoded"]).unwrap();
        assert_eq!(options.history.mode, HistoryMode::Off);
        // Never serialized, so presets and sidecars do not change.
        let json = serde_json::to_string(
            &Cli::try_parse_from(["raw-autotune", "."])
                .unwrap()
                .into_options()
                .unwrap()
                .1,
        )
        .unwrap();
        assert!(!json.contains("history"));
    }

    #[test]
    fn local_tone_accepts_the_closed_unit_interval() {
        assert_eq!(options_with_local_tone("0").unwrap().1.local_tone, 0.0);
        assert_eq!(options_with_local_tone("1").unwrap().1.local_tone, 1.0);
    }

    /// Omitting the flag has to be distinguishable from passing 0, or the
    /// automatic decision could not be turned off.
    #[test]
    fn preview_exposure_is_automatic_when_omitted_and_zero_disables_it() {
        let options = |arguments: &[&str]| {
            Cli::try_parse_from(arguments)
                .unwrap()
                .into_options()
                .unwrap()
                .1
                .preview_exposure
        };
        assert_eq!(options(&["raw-autotune", "."]), None);
        assert_eq!(
            options(&["raw-autotune", ".", "--preview-exposure", "0"]),
            Some(0.0)
        );
        assert_eq!(
            options(&["raw-autotune", ".", "--preview-exposure", "0.5"]),
            Some(0.5)
        );
    }

    /// Rejection may happen in clap or in `into_options` — a leading minus is
    /// an unknown argument before it is ever an out-of-range float. What must
    /// not happen is a bad strength reaching the controller.
    #[test]
    fn preview_exposure_still_rejects_out_of_range_values() {
        for value in ["-0.01", "1.01", "NaN", "inf"] {
            let accepted = Cli::try_parse_from(["raw-autotune", ".", "--preview-exposure", value])
                .is_ok_and(|cli| cli.into_options().is_ok());
            assert!(!accepted, "{value} was accepted");
        }
    }

    #[test]
    fn local_tone_rejects_out_of_range_and_non_finite_values() {
        for value in ["-0.01", "1.01", "NaN", "inf"] {
            assert!(
                options_with_local_tone(value).is_err(),
                "{value} was accepted"
            );
        }
    }

    #[test]
    fn semantic_sky_highlights_are_explicit_and_bounded() {
        assert!(
            Cli::try_parse_from(["raw-autotune", ".", "--semantic-sky-highlights", "1",]).is_err()
        );
        let options = Cli::try_parse_from([
            "raw-autotune",
            ".",
            "--semantic",
            "--semantic-sky-highlights",
            "1",
        ])
        .unwrap()
        .into_options()
        .unwrap()
        .1;
        assert!(options.semantic);
        assert_eq!(options.semantic_sky_highlights, 1.0);

        for value in ["-0.01", "1.01", "NaN", "inf"] {
            let accepted = Cli::try_parse_from([
                "raw-autotune",
                ".",
                "--semantic",
                "--semantic-sky-highlights",
                value,
            ])
            .is_ok_and(|cli| cli.into_options().is_ok());
            assert!(!accepted, "{value} was accepted");
        }
    }

    #[test]
    fn semantic_sky_chroma_is_explicit_and_bounded() {
        assert!(Cli::try_parse_from(["raw-autotune", ".", "--semantic-sky-chroma", "1"]).is_err());
        let options = Cli::try_parse_from([
            "raw-autotune",
            ".",
            "--semantic",
            "--semantic-sky-chroma",
            "1",
        ])
        .unwrap()
        .into_options()
        .unwrap()
        .1;
        assert_eq!(options.semantic_sky_chroma, 1.0);

        for value in ["-0.01", "1.01", "NaN", "inf"] {
            let accepted = Cli::try_parse_from([
                "raw-autotune",
                ".",
                "--semantic",
                "--semantic-sky-chroma",
                value,
            ])
            .is_ok_and(|cli| cli.into_options().is_ok());
            assert!(!accepted, "{value} was accepted");
        }
    }

    #[test]
    fn ordinary_cli_uses_the_unattended_archive_profile() {
        let options = Cli::try_parse_from(["raw-autotune", "."])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        let expected = RunOptions::automatic(PathBuf::from("raw-autotune-output"));

        assert_eq!(options.output_dir, expected.output_dir);
        assert_eq!(options.format, expected.format);
        assert_eq!(options.preset, expected.preset);
        assert_eq!(options.jobs, expected.jobs);
        assert_eq!(options.write_sidecar, expected.write_sidecar);
        assert_eq!(options.jpeg.quality, expected.jpeg.quality);
        assert_eq!(
            options.jpeg.optimized_huffman,
            expected.jpeg.optimized_huffman
        );
        assert_eq!(options.jpeg.subsampling, expected.jpeg.subsampling);
        assert_eq!(options.raw_color_path, expected.raw_color_path);
        assert_eq!(options.sub_black, expected.sub_black);
        assert_eq!(options.demosaic, expected.demosaic);
        assert_eq!(options.hot_pixels, expected.hot_pixels);
        assert_eq!(options.highlight_contrast, expected.highlight_contrast);
        assert_eq!(
            options.highlight_reconstruction,
            expected.highlight_reconstruction
        );
        assert_eq!(options.highlight_method, expected.highlight_method);
        assert_eq!(options.semantic_sky_highlights, 0.0);
        assert_eq!(options.semantic_sky_chroma, 0.0);
        assert_eq!(options.full_dng_color, expected.full_dng_color);
        assert_eq!(options.lens_correction, expected.lens_correction);
        assert!(options.hue_sat_map.is_none());
        assert_eq!(options.hue_sat_map_strength, 0.0);
        assert_eq!(options.summary_path, expected.summary_path);
        assert!(!options.semantic);
        assert!(!options.illuminant);
        assert!(!options.scene_classify);
        assert_eq!(options.hdr, 0.0);
        assert_eq!(options.local_tone, 0.0);
    }

    #[test]
    fn survey_bundle_enables_observational_models_and_moves_no_tone_flags() {
        let options = Cli::try_parse_from(["raw-autotune", ".", "--bundle", "survey"])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        assert!(options.semantic);
        assert!(options.illuminant);
        assert!(options.scene_classify);
        assert_eq!(options.hdr, 0.0);
        assert_eq!(options.local_tone, 0.0);
        assert_eq!(options.preset, Preset::Auto);
    }

    #[test]
    fn standard_uses_the_stronger_tone_without_a_hue_sat_map() {
        let options = Cli::try_parse_from(["raw-autotune", ".", "--preset", "standard"])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        assert_eq!(options.preset, Preset::Standard);
        assert!(options.hue_sat_map.is_none());
        assert_eq!(options.hue_sat_map_strength, 0.0);
    }

    #[test]
    fn vivid_uses_the_standard_tone_and_bundled_sony_hue_sat_map() {
        let options = Cli::try_parse_from(["raw-autotune", ".", "--preset", "vivid"])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        assert_eq!(options.preset, Preset::Vivid);
        assert!(options.preset.uses_standard_tone());
        let map = options
            .hue_sat_map
            .expect("vivid must load its bundled map");
        assert_eq!(map.source, PathBuf::from("profiles/SONY_ILCE-7C.dcp"));
        assert_eq!(options.hue_sat_map_strength, 1.0);
    }

    #[test]
    fn punchy_remains_a_compatibility_alias_for_standard() {
        let options = Cli::try_parse_from(["raw-autotune", ".", "--preset", "punchy"])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        assert_eq!(options.preset, Preset::Standard);
        assert!(options.hue_sat_map.is_none());
    }

    #[test]
    fn hdr_bundle_sets_slice8_strength_and_keeps_local_tone_off() {
        let options = Cli::try_parse_from(["raw-autotune", ".", "--bundle", "hdr"])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        assert_eq!(options.hdr, BUNDLE_HDR_STRENGTH);
        assert_eq!(options.local_tone, 0.0);
        assert!(!options.semantic);
    }

    #[test]
    fn local_tone_bundle_sets_slice8_strength() {
        let options = Cli::try_parse_from(["raw-autotune", ".", "--bundle", "local-tone"])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        assert_eq!(options.local_tone, BUNDLE_LOCAL_TONE_STRENGTH);
        assert_eq!(options.hdr, 0.0);
    }

    #[test]
    fn explicit_hdr_strength_wins_over_the_bundle_default() {
        let options = Cli::try_parse_from(["raw-autotune", ".", "--bundle", "hdr", "--hdr", "0.7"])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        assert_eq!(options.hdr, 0.7);
    }

    #[test]
    fn hdr_bundle_rejects_an_explicit_local_tone() {
        assert!(
            Cli::try_parse_from([
                "raw-autotune",
                ".",
                "--bundle",
                "hdr",
                "--local-tone",
                "0.2"
            ])
            .unwrap()
            .into_options()
            .is_err()
        );
    }

    #[test]
    fn standardized_lens_correction_can_be_disabled() {
        let options = Cli::try_parse_from(["raw-autotune", ".", "--no-lens-correction"])
            .unwrap()
            .into_options()
            .unwrap()
            .1;
        assert_eq!(options.lens_correction, LensCorrectionMode::Off);
    }

    #[test]
    fn exact_profile_lens_correction_is_explicitly_opt_in() {
        let options =
            Cli::try_parse_from(["raw-autotune", ".", "--lens-correction", "profile-exact"])
                .unwrap()
                .into_options()
                .unwrap()
                .1;
        assert_eq!(options.lens_correction, LensCorrectionMode::ProfileExact);
    }

    #[test]
    fn spatial_highlight_methods_require_full_strength() {
        for method in ["raw-pyramid", "harmonic"] {
            let rejected = Cli::try_parse_from([
                "raw-autotune",
                ".",
                "--highlight-method",
                method,
                "--highlight-reconstruction",
                "0.75",
            ])
            .unwrap()
            .into_pipeline_options();
            assert!(
                rejected.is_err(),
                "{method} accepted partial reconstruction strength"
            );

            let (_, _, selected) = Cli::try_parse_from([
                "raw-autotune",
                ".",
                "--highlight-method",
                method,
                "--highlight-reconstruction",
                "1",
            ])
            .unwrap()
            .into_pipeline_options()
            .unwrap();
            assert!(selected.is_spatial());
        }

        let (_, options, selected) = Cli::try_parse_from(["raw-autotune", "."])
            .unwrap()
            .into_pipeline_options()
            .unwrap();
        assert_eq!(selected, HighlightMethod::Harmonic);
        assert_eq!(options.highlight_method, HighlightMethod::Harmonic);
        assert_eq!(options.highlight_reconstruction, 1.0);

        let (_, options, selected) = Cli::try_parse_from([
            "raw-autotune",
            ".",
            "--highlight-method",
            "current",
            "--highlight-reconstruction",
            "0.75",
        ])
        .unwrap()
        .into_pipeline_options()
        .unwrap();
        assert_eq!(selected, HighlightMethod::Current);
        assert_eq!(options.highlight_method, HighlightMethod::Current);
    }
}
