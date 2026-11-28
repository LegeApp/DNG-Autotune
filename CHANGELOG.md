# Changelog

## Unreleased — OpenArc folded in

OpenArc is retired and what it still had over this project comes here
(milestone `raw-autotune.milestone.absorb-openarc`). Its archive container
does not: an LZMA2 tar of JPEG XL files saves almost nothing.

### Non-RAW sources keep what they carry

The GUI's non-RAW encode path decoded everything to 8-bit RGB, converted any
profile to sRGB and had no alpha path, so a 16-bit TIFF lost its depth, a
Display P3 photo was clipped and a transparent PNG lost its transparency.
`src/bin/raw-autotune-gui/source.rs` now decodes each source at its own depth
and channel count, with rules ported from OpenArc's `image_source.rs`:

- 16-bit sources encode at 16 bits in JPEG XL, PNG and TIFF; a source that
  held 9 to 15 bits is declared at that depth in JPEG XL.
- Greyscale stays one channel (lossless in JPEG XL, whose lossy track is
  RGB-only).
- A fully opaque alpha channel is dropped; alpha in use is encoded as a JPEG
  XL extra channel. OpenArc stored such files unchanged because jpxl could
  not encode alpha then; it can now.
- Colour profiles are classified by what they do to probe colours. sRGB
  re-issues encode as they are, a profile inside the sRGB gamut is converted
  at the source depth, Display P3 and Rec.2020 are stored losslessly under
  their own signalling.
- Where the output cannot carry the source — JPEG and transparency, JPEG XL
  and Adobe RGB or ProPhoto, a lossy Display P3 JPEG that lossless JPEG XL
  would only enlarge — the original is copied unchanged and the tile says
  `copied` with the reason.

The library gains `encode_jxl_pixels` (`JxlPixels`, `JxlColorSpace`,
`jxl_requires_lossless`) for greyscale, alpha and declared colour spaces.
`encode_jxl` and every CLI output are unchanged. Measured by 17
`source_fidelity` tests that decode the output with jxl-oxide: bit depth and
channel layout from the header, alpha and lossless samples back exactly.

### JPEG XL and AVIF are copied; HEIC and BPG are decoded, never encoded

`.jxl` and `.avif` files are listed without a preview and copied byte for byte
(5 `passthrough` tests, using files that are not images at all, so a decode
attempt would fail them). A job that strips metadata refuses the copy rather
than publish what it was asked to remove.

HEIC/HEIF and BPG stay decodable through `still265`, which is now used for
decoding only (owner ruling, 2026-11-28, corrected the same day: an earlier
reading removed the dependency outright, and that was reverted). A batch now
takes the decoded frame at its own depth instead of still265's 8-bit RGB: a
10-bit HEIC is declared as 10 bits in its JPEG XL output and a 12-bit BPG as
12, converted from YCbCr at that precision with OpenArc's rule (chroma
replicated, range and matrix from the stream). The library's
`encode_jxl_pixels_at_depth` declares such depths. Measured on fixtures made
with still265's own encoder: the lossless JPEG XL of a 10-bit HEIC returns
its ten-bit samples exactly, and an 8-bit HEIC or BPG decodes to the same
bytes as its browser preview.

### Encode history

Ported from OpenArc's per-user tracking table (its archive container and
archive-mapping tables are not carried over). When a source has been encoded
before, raw-autotune now says so, with the date and the output path:
`encoded before on 2026-11-02, saved to D:\Photos\jxl\IMG_0412.jxl (JPEG XL,
score 90)`.

- `src/history.rs`: a SQLite store (`rusqlite`, SQLite compiled in) with one
  current row per source SHA-256 — source path, size and mtime, output path,
  format, quality (JPEG quality or JPEG XL score; TIFF, PNG and JPEG XL 100
  marked lossless), UTC encode time, tool version. Keyed by content, so a
  renamed or moved file is still recognised. A second table remembers each
  path's size, mtime and hash, so an unchanged file is not read again; any
  change of size or mtime re-hashes it. WAL plus a 5 s busy timeout let the GUI
  and a CLI run share the database. It lives in the platform data directory
  (`encode-history.sqlite3`), or wherever `RAW_AUTOTUNE_HISTORY_DB` points.
- Command line: every successful write is recorded; sources encoded before get
  a `NOTE` line before anything develops. `--skip-encoded` skips them instead
  (summary status `skipped`, with the earlier output as `output`);
  `--no-history` neither reads nor writes the database. `--dry-run` does not
  open it at all. A database that cannot be opened is reported once and the
  batch carries on. The lookup runs after `--pool-noise` has pooled every
  input, so skipping a file never changes how another develops.
- GUI: starting a batch looks its files up on a history thread; files encoded
  before are listed in place of the browser, with *Skip these*, *Encode all
  again* and *Back*. Every file the batch writes, RAW or not, is recorded once
  with the slider's quality.
- Library: `RunOptions::history` (never serialized, off by default, so
  embedders and `run_options_from_args` callers never touch the user's
  history unasked) and a new `BatchEvent::FileEncodedBefore`.

**Output is unchanged.** Rendering never reads the history; the sidecar and
summary schemas are untouched (`skipped` is an existing status). The cost is
one read of each source per new path or changed file: hashing is ~0.1 s per
64 MB on a SHA-NI host (`sha256sum` here), against seconds to develop one RAW.
### Video report

`raw-autotune <INPUT>... --video-report [--video-report-json FILE]` lists the
videos among the inputs with a verdict each (efficient / worth re-encoding /
unanalysed, with the codec, size, bitrate and bits per pixel per frame that
decided) and a summary, and develops nothing. The library module is
`raw_autotune::video` (`Prober`, `VideoReport`, `Verdict`). Ported from
OpenArc's ffprobe analyzer with its thresholds; videos are never encoded, only
`ffprobe` is spawned, each call is killed after 5 s, and a missing ffprobe
leaves every video `unanalysed` with one note instead of failing the run.
OpenArc's stage-and-wait flow is not ported. Checked on two synthesised 1 s
clips: libx264 at 100 kbit/s measures 0.022 bit/px/frame (efficient), MJPEG
q2 measures 1.293 (worth re-encoding) (`tests/video_probe.rs`).

### Phone import

Connected phones appear under *PHONES* in the GUI sidebar; clicking one copies
its new photos and videos into `<Pictures>/Phone imports/<name> (<id>)/` and
browses it. Library: `raw_autotune::phone` (`detect_phones`, `import_phone`).
Ported from OpenArc's `phone_backup` without the archiver: detection over
Windows MTP (`winmtp`, vendored as `crates/winmtp`, Windows-only) and over
mounted filesystems elsewhere, with a per-device manifest so a repeat import
fetches only new files. Changed from OpenArc: nothing is ever overwritten or
deleted (OpenArc's staging cache re-copied changed files in place and pruned
files gone from the phone); MTP files are matched by path and size, not by
object id; GVFS mounts find `DCIM` under the storage volume (OpenArc looked
only at the mount's top level, where a GVFS MTP mount has its storage
volumes, so by reading its code a GVFS phone would have imported nothing); `Documents`
and `Downloads` are no longer imported; hidden folders are skipped. Tested on
fake device trees in temp folders (`phone_import_*`: a first import copies 4
files, a second after adding one copies exactly 1). The Windows MTP path
type-checks (`cargo clippy --target x86_64-pc-windows-msvc --all-targets`)
but has not been run against a device.

## 0.2.0 — one repository: library, CLI and GUI, with JPEG XL output

### JXL Batch Studio becomes `raw-autotune-gui`

The studio GUI, which already linked this crate for RAW development, now lives
here as the `raw-autotune-gui` binary. Its git history is merged in
(`git log --follow src/bin/raw-autotune-gui/app.rs` reaches its first commit),
and its two AKR decisions were re-proposed under `raw-autotune.gui.*`. New in
the merge: *RAW files only*, *Include subfolders*, TIFF/PNG output, and an
*Advanced options* pane that exposes every CLI flag (generated from the clap
definition, validated by the CLI's parser; a test fails if a flag is missing).
RAW files in a GUI batch now run through the library batch with those options,
so a GUI render equals a CLI render for the same flags; previously the GUI
always used the automatic profile.

### JPEG XL output

`--format jxl`, with `--jxl-quality` (SSIMULACRA2 floor, default 90; 100 is
lossless), `--jxl-speed`, `--jxl-lossless-effort`, `--jxl-bit-depth` (16 by
default) and `--jxl-fallback` (default `best-effort`). Encoded by `jpxl`; EXIF
in the container's `Exif` box, colour space signalled as sRGB. On the 600x338
test DNGs, a q90 16-bit file is 45 KB against 86 KB for the default q95 JPEG
and 1.22 MB for the TIFF; lossless is 772 KB and decodes to exactly the TIFF's
samples (`tests/black_box_api.rs`).

### A black-box library API

- `process_file`, `run_batch`/`run_jobs` (moved out of `main.rs`, which is now
  a thin front end), `BatchEvent` progress, `CancelToken` cancellation,
  `run_options_from_args`, `encode_jxl`, all re-exported at the crate root.
- `RunOptions` serializes both ways (missing fields default), implements
  `Default`, and has the single `validate()` the CLI and the in-memory API now
  share (previously two copies). Messages name the field and the flag.
- `preset = Vivid` loads its bundled table from every entry point, not only
  the CLI.
- `render_file`/`render_file_rgb16` catch decoder panics like the batch did.
- The model pack is also found through `$RAW_AUTOTUNE_MODELS` and beside the
  executable.
- `--recursive` is accepted (the default, now spellable); a cancelled batch's
  summary carries `cancelled`, omitted when zero.

**Output is unchanged.** Over the three test DNGs, JPEG, TIFF and PNG renders
are byte-identical to 0.1.19 once the version string in EXIF `Software` is held
equal, and the `--dry-run` summaries match field for field (ignoring
`elapsed_ms`). The toolchain moves to Rust 1.97.1 (required by `still265`);
the lints it adds were fixed or locally allowed without touching behaviour.

## Unreleased — a standalone front-end

### Correct cyan/black surrounds around bright lights

The guided chroma denoiser fitted unbounded scene-linear colour differences
against a bounded luminance guide. Bright warm lamps could drive that fit past
neutral into cyan in the surrounding shadows, producing the dark patches seen
in `_DSC1190` and `_DSC1219` before JPEG XL encoding.

The guided path now divides colour differences by the guide's own
`max(Y, 0) + MID_GRAY` scale before filtering and restores it afterwards.
Per-pixel luminance is preserved; no lamp detector, colour mask, or new clipping
rule is involved. The box-only and inactive denoising paths are unchanged.
The automatic profile advances to `archive-auto-v9` because guided-denoised
pixels change. A warm-light regression fails on the old implementation and
passes after the correction; both original RAWs were re-rendered and inspected.
See [measurements and comparisons](docs/evidence/warm-light-blackouts-20261006/README.md).

### The memory budget was 7% under the cost it exists to bound

`PEAK_BYTES_PER_PIXEL` was fitted at 0.1.18 from a corpus maximum of 52.4 B/px
and set to 56. Re-swept at 0.1.19 over 33 frames spanning 10.0 to 49.9
megapixels and all four sources, with every per-pixel operator forced on, the
real maximum is **60.7 B/px** — so ordinary feature work had walked past the
constant without anything catching it, and the planner was budgeting under the
cost on exactly the path that carries no other reserve.

The sweep is sharply bimodal and the ceiling is structural rather than a
property of one frame: every frame the guided chroma stage engages on lands in
60.3–60.7 B/px whatever its size or source, and every frame it does not lands
in 39.5–42.5. `PEAK_BYTES_PER_PIXEL` is now **68**, chosen above the 65 the old
rounding rule would give precisely because the old value was fitted tight enough
to drift unnoticed.

Two costs the planner could not see are now line items of their own.

**The spatial estimators no longer reserve what they used to need.** `Harmonic`
reserved 64 B/px and `RawPyramid` 24, fitted when the solver allocated a
full-frame working copy and a grid-sized row map per clipped region and its
transient was the tallest thing in the process. After the allocation pass below
it is not: measured against the same frame at `--highlight-method current`,
harmonic now adds at most **1.89 B/px** and raw-pyramid **0.75**. Both reserves
are **8** — about four times the worst measurement, and deliberately not zero, so
a future solver's growth shows up in the budget rather than in an OOM kill.

That reserve was large enough to distort the ordering it fed: at 64 B/px a 24 MP
Bayer frame was budgeted above a 50 MP Expert RAW one, though their measured
peaks are 1464 MiB and 2075 MiB the other way round. With it fitted, pixels
dominate again and the biggest file in a mixed batch binds, which is what a
shared queue wants. `linear_raw_does_not_reserve_harmonic_bytes` and its
neighbour now assert against the constants instead of spelling `24` and `64`
out, so the next re-fit cannot change the code and its own check together.

**The semantic models were not budgeted at all.** `--scene-classify`,
`--semantic` and `--semantic-faces` load an ONNX graph and run it on a fixed
288x192 proxy, so the cost is flat rather than per-pixel: measured +234 MiB at
10.5 MP, +315 MiB at 24.3 MP and +273 MiB at 49.9 MP. `SEMANTIC_MODEL_BYTES`
(384 MiB) is now added once per worker when `RunOptions::loads_semantic_models`
says a model will be loaded. At `--highlight-method current --scene-classify`
the old budget was 31% under what the run used.

Where the old and new budgets sit against measurement, worst-case flags:

| case | measured | old budget | new budget |
| --- | --- | --- | --- |
| 10.5 MP, `current` | 0.65 GiB | 0.61 GiB (**0.94x**) | 0.73 GiB (1.12x) |
| 24.3 MP, `current` | 1.39 GiB | 1.33 GiB (**0.96x**) | 1.60 GiB (1.16x) |
| 24.3 MP, `+--scene-classify` | 1.74 GiB | 2.78 GiB (1.60x) | 2.16 GiB (1.24x) |
| 49.9 MP LinearRaw | 2.03 GiB | 2.67 GiB (1.32x) | 3.23 GiB (1.59x) |

Net effect on scheduling, same machine and the same ~21 GiB available: a 60-file
Sony batch at `--jobs auto` goes from 8 workers to 13, and a 24 MP frame from
2.78 GiB budgeted to 1.79. Wall clock barely moves on a 20-core machine already
saturated at 8 workers (46.8 s to 42.2 s), because the worker count stopped
being the bottleneck there; the change matters on the memory-constrained
machines where the old numbers forced one or two workers, and it closes the
under-budget. Output is byte-identical across all 60 files, as it must be — the
worker count never reaches the render path.

**Rejected: caching the ONNX sessions.** Each inference site calls
`OnnxSession::from_path` per image, so the model is re-read and re-prepared for
every file. A process-wide cache keyed by path was implemented and measured over
a four-file batch: no time saved at all (19.16 s to 19.75 s at `--jobs 1`), and
peak RSS **worse** — 1354 MB to 1592 MB at `--jobs 1`, 2353 MB to 2740 MB at
`--jobs 4`. The ~300 MB is the inference workspace, not the graph, so loading is
already cheap; caching only converts a transient into a resident and raises the
figure the planner budgets. Reverted.

### The pipeline stopped allocating a grid per region

Stage timing on a 24 MP A7C frame put 81% of the wall clock inside `develop`,
and 3.9 s of that inside `reconstruct_cfa` — reconstructing 4 267 clipped
photosites out of 24.3 M. The arithmetic was not the cost. `solve_region_direct`
took a full-frame `current.to_vec()` (144 MB) and a `vec![usize::MAX;
grid.value.len()]` row map (48 MB per channel) **per connected region**, and
`fully_clipped_components` took two more grid-sized `Vec<bool>`, so a frame with
69 regions allocated, zeroed and copied roughly 20 GB to change 0.018% of its
photosites. That is also where the process's 10.6 M minor page faults came from.

Those buffers are now one `RegionScratch` per frame, and the direct solve edits
`current` in place with an undo log instead of working on a copy: the writes were
always confined to the cells it copied back on success, so recording them is what
lets a failed solve hand the iterative fallback the buffer it used to find. Every
scratch buffer is left in its neutral state by whoever borrows it. `depth_map`
and `fully_clipped_components` clear only the cells they can have touched, which
is bounded by the region rather than the grid.

Seven full-frame loops that were serial for no reason now run on the rayon pool,
each split so the arithmetic order inside a pixel is unchanged and the split
point cannot be observed: `propagate_mosaic_confidence`, `build_grid` (fused with
its finalisation pass, which also removes a whole extra grid of accumulators),
the pyramid `reduce`, `apply_sensor_knee`'s write pass, the clipped-site scan,
the post-hot-pixel confidence recompute, and `sharpen`'s apply pass. `sharpen`'s
`correction_sum` stays a single in-order `f64` walk — splitting it would move the
reported `mean_correction` — and reuses the correction plane it already owns
rather than allocating a second one to sum afterwards.

Three memory changes, all in the stage that holds the high-water mark.
`tone::render` renders and encodes in 16 384-pixel blocks, so the display-linear
values never exist as a whole frame (12 B/px, 288 MB on 24 MP, previously alive
alongside both the scene-linear input and the `u16` output). The pyramid level
stack is dropped once `pyramid_prediction` has read it, and that prediction is
moved into `harmonic_prediction` rather than copied. `apply_sensor_knee` takes
the caller's existing pre-knee copy instead of making its own, and
`reconstruct_cfa` only makes that copy once a frame is past the archive-speed
floor, so a declined frame no longer pays 97 MB for a buffer it never reads.

Measured on `_DSC1289` (the frame the joint-chromaticity entry below used),
release profile, `--jobs 1`, median of three back-to-back runs of each binary on
an otherwise idle machine:

| | before | after |
| --- | --- | --- |
| wall clock | 21.94 s | **7.31 s** |
| peak RSS | 1 334 116 KB | **1 056 584 KB** |
| minor page faults | 10 651 218 | **780 547** |
| system time | 11.71 s | **1.25 s** |

The rendered JPEG is byte-identical (same MD5). Over the standing gate corpus —
`raw/arw` and `raw/raw_old`, 268 files — the `--dry-run --summary` output is
identical field by field ignoring `elapsed_ms`, and that survey went from
1286.8 s to **196.0 s** wall at `--jobs 6`, with system time from 1430.9 s to
99.3 s and peak RSS from 3403 MB to 2900 MB. Two `--jobs 8` runs are
byte-identical to each other and to the pre-change baseline. 407 tests, clippy
and `cargo fmt --check` are clean.

`HighlightMethod::Harmonic`'s 64 bytes/pixel batch-planner reserve and
`PEAK_BYTES_PER_PIXEL` are deliberately left alone. Both were fitted on Sony CFA
frames only, the cost of overestimating is one fewer worker and the cost of
underestimating is a batch killed hours in, and lowering them is a scheduling
decision that wants its own corpus measurement across every source in
`docs/STATUS.md` rather than a side effect of this change.

`a_failed_direct_solve_leaves_the_buffer_untouched` covers the one path where the
in-place solve could differ from the copy it replaced: a fixture that solves one
channel and then poisons the next channel's right-hand side, asserting the buffer
and the scratch both come back as they went in. It fails if the rollback is
removed.

### `--preset vivid` is now the profile's calibration, not a table laid over ours

A DCP's `ProfileHueSatMapData` encodes the residual left by *that profile's*
`ForwardMatrix`. We were applying the bundled ART/RawTherapee ILCE-7C table on
top of the transform derived from the RAW's own calibration, which made it a hue
rotation with no basis: measured at +15° on blue and +10° on warm, visible as
lavender skies and yellow-green foliage. Three changes, all confined to paths
that load a profile; `auto` and `standard` are byte-identical.

**The matrix comes from the same profile.** `dngcolor::gather` is split into
`gather_profile` (the calibration half) and `attach_neutral` (the scene white),
because the two halves need not come from the same file — a DNG carries both, a
standalone DCP only the first. `camera_to_working_from_profile` composes the
DNG 1.7 model from the DCP's `ColorMatrix1/2` and `ForwardMatrix1/2` with the
neutral still taken from the RAW.

**The illuminants interpolate.** `solve_white` returns the scene CCT from that
same solve, so the profile's `CalibrationIlluminant1` (Std A) and
`CalibrationIlluminant2` (D65) finally blend on an ARW. Before this no Sony file
could produce a CCT at all, and all 86 used the D65 table alone.

**A mismatched profile is declined.** `UniqueCameraModel` is compared to the
file's make and model; on a mismatch neither half applies, a warning names both,
the sidecar records `hue_sat_map.skipped`, and the batch prints how many files
it reached. Measured over the same 102 pairs: all 16 Samsung frames are now
byte-identical to `standard` and all 86 Sony frames differ.

Against `standard` on the same pixels, vivid goes from chroma ×1.46 / blue
+15.2° / warm +9.6° to **×1.11 / +3.4° / +0.6°**, and overshoot on the camera's
own `C* > 40` pixels falls from 25.5% to 4.7%. `raw/indoor_tungsten`, the set
the missing interpolation hurt most, flips from 10.9° worse than `standard` on
blue to 5.2° better.

A third arm tested whether `standard`'s global `saturation` 1.27 was now
double-counting the calibration. It is not: returning that scalar to 1.00 drops
chroma on the camera's boldest pixels to 0.585 — below `standard`'s own 0.698 —
and desaturates 10.5% of them. Once paired with its matrix the table is nearly
chroma-neutral (×1.11), a correction rather than a boost, so the grade's scalar
stays where the midtone work placed it and **`standard` is unchanged**.

Sidecar schema for the `color.hue_sat_map` block goes 27 → 28: the block now
also appears on declined frames, carrying `skipped` and `strength: 0`, and the
`dng_color` beside it carries `profile_source` when a standalone DCP drove the
conversion. Evidence in `docs/evidence/huesatmap-calibration-20260829/`;
`tests/profile_calibration.rs` pins the four rules on the corpus.

### `standard` vs `vivid`: measured guidance, and three caveats on the table

102 RAW+JPEG pairs (86 Sony, 16 Samsung), three arms of the same binary,
graded in CIELAB against the camera's own JPEG by the new
`tools/compare_presets.py`. Evidence in
`docs/evidence/preset-standard-vivid-20260829/`.

The check the work item asked for passes outright: **`vivid` never neutralises
saturated colour.** The share of `standard`'s `C* > 40` pixels that `vivid`
drops more than a quarter below is 0.00% median, 0.9% on the worst frame.

What it does is lift chroma ×1.46 and rotate hue: blue +15° toward violet,
warm +10° toward yellow. It is the only preset that reaches the camera's own
chroma where the camera is boldest (`C sat` 0.70 → 0.96; `auto` is 0.65), and
it does so by pushing the whole frame from 1.17× to 1.71× the camera's mean
chroma. Its hue error against the camera goes *up* on four of the five Sony
sets. `README.md` now says when to reach for each.

Three properties of the bundled table came out of the sidecars and are
recorded, not changed:

- The profile's Std A table never runs on the camera it was made for. The
  HueSatMap interpolates its two calibration illuminants only when a CCT is
  available, and that CCT comes from the full DNG colour path, which needs a
  DNG `ColorMatrix1` tag an ARW does not carry. 86/86 Sony frames used the D65
  table alone; 16/16 Samsung DNGs interpolated. `raw/indoor_tungsten` is the
  worst Sony set as a result (blue hue error 11.4° → 24.5°).
- Nothing compares the DCP's `UniqueCameraModel` to the file being developed.
  `--preset vivid` on a Samsung DNG silently applies the A7C table: warm
  chroma 1.66× the camera, warm hue 24° off.
- The table is applied without the DCP's own `ForwardMatrix`, so it is a look
  rather than a calibration even on the A7C.

### `--bundle` groups off-by-default features; `--preset` stays the tone look

`--preset` is now `neutral` / `auto` / `standard` / `vivid`. `standard` renames
the former `punchy` grade (the old spelling remains a compatibility alias), and
`vivid` applies the bundled public-domain Sony A7C HueSatMap on that same grade.
Both are opt-in; `auto` remains the archive default.
`--bundle` is a new, orthogonal grouping of operators that were left off the
automatic archive path:

| Bundle | Expands to | Pixels |
|---|---|---|
| `archive` (default) | nothing extra | archive-auto-v8 |
| `survey` | `--semantic --illuminant --scene-classify` | identical |
| `hdr` | `--hdr 0.5` | experimental |
| `local-tone` | `--local-tone 0.35` | experimental |

Measured-rejected or ungated operators are not in a bundle: local-WB, sky
semantic policies, compression-ratio 0.6, `--hue-sat-map`, `--semantic-faces`,
Lensfun `profile-exact`. Explicit non-zero `--hdr` / `--local-tone` still wins
over the bundle default; the two operators stay mutually exclusive.

### Slice 8 reconstruction ground-truth on the backlit2 exposure pairs

The photographer's less- vs more-exposed hand-to-sky pair (`_DSC1345` 1/250
f/10 ISO 100 vs `_DSC1346` 1/3200 f/10 ISO 100, −3.68 EV) and the window pair
(`_DSC1349` vs `_DSC1348`, +3.35 EV) are the reconstruction bench. Stage dumps
cannot score it: `render_baseline` display-clips at 1.0, so scaling the dark
frame by 12× compared reconstructed luma to a clipped white. `examples/probe-highlight-gt.rs`
compares scene-linear OKLab chroma of reconstructed pixels to the EXIF-scaled
dark frame. Local-tone and HDR stay opt-in: colour continuity vs this GT is
the gate, not luminance compression. Evidence in
`docs/evidence/slice8-recon-20260828/`.

### Candidate D: public-domain ART/RawTherapee ILCE-7C HueSatMap, default off

CamSDD has no colour chart (it is a 30-class scene-JPEG dataset). A ColorChecker
is not available. The ART/RawTherapee `SONY ILCE-7C.dcp` (`ProfileCopyright` =
`public domain`, HueSatMap 90×30×1 dual-illuminant StdA/D65, identity tone
curve) is the table. `--hue-sat-map profiles/SONY_ILCE-7C.dcp` applies it after
the colour matrix in ProPhoto HSV; omitted, or `--hue-sat-map-strength 0`, is
byte-identical to the matrix path. Adobe DCP contents are still not shippable.
Not in the automatic profile. Attribution in `profiles/README.md`.

### Backlit tone policy A/B on `raw/raw_backlit2`: no fill ships

Fourteen new RAW+JPEG contre-jour pairs (hand against sun/sky, plus
architecture and window). The classifier sees Backlight on the hand
series; geometric centre-vs-surround never clears the 1.25 EV
corroboration margin (off-centre silhouettes go *negative*; centred fill
hands only +0.21 EV), so fusion stays `observed`. Default
preview-guided exposure already matches the camera’s silhouette-vs-fill
(median key +0.06 EV; fill hands −0.01/+0.01 EV). `--no-preview` on the
dusk silhouettes is +3.5 EV and ruins them. A “backlit ⇒ fill” policy
would be that independent path. Do not consume `backlit == Actionable`
for a tone change. Evidence in
`docs/evidence/phase4-backlit2-20260828/`. No pixel moves.

### Indoor WB-corrector A/B: local mixed-light correction fails the camera JPEG gate

Phase 4's remaining indoor policy ("WB-corrector gate consuming
indoor-actionable") was measured on the 9-pair `raw/indoor_tungsten` set.
`--local-white-balance 1` moved every frame it touched *away* from the
camera JPEG (batch mean hue 18.3° → 30.9°, `_DSC1325` 16.7° → 93.2°).
The operator found two "lights" 0.04–0.12 apart inside single-illuminant
tungsten rooms and neutralized them. Indoor-actionable therefore must not
enable that operator. C5 vs as-shot on the tungsten-actionable cluster is
only 1.2–4.1°, against a 9–25° default hue residual vs the camera JPEG, so
a global C5 von Kries swap is not that gap either. Fusion itself is fine
(five genuine tungsten frames actionable, daylight-contaminated ones
observed). No pixel moves. Evidence in
`docs/evidence/phase4-indoor-wb-20260827/`.

### Spatial-floor census and LinearRaw memory reserve — no default pixels move

The two leftover archive-speed questions are closed by a measurement and a
header-only planner fix. Evidence in
`docs/evidence/spatial-floor-sweep-20260827/`.

**Floor sweep (n=381 CFA files).** `DEFAULT_SPATIAL_CLIPPED_FLOOR` (1e-5)
had never been swept; the 29-frame sample looked like a wide empty band
between 0 and 7.3e-6, so the constant might not matter. That band was a
reporting artifact: a declined frame's Current-path sidecar hard-coded
`clipped_cfa_sites` to 0 even though `reconstruct_cfa` had counted them.
Folding those counters onto the report (pixels untouched) and re-running
`--dry-run --summary` over every CFA file in `raw/` gives: 99 frames at
zero sites, **71 in (0, 1e-5) with 1–224 sites**, 211 at or above the
floor. There is no empty band. 1e-5 still matches the original "few
hundred isolated sites" cost rationale; the HDR-evaluation defect frames
sit at ≥1%, three orders above. Keep the constant. The floor continues
to gate on CFA sites at `VALID_CONFIDENCE_MAX`, not on two-or-more-channel
demosaiced pixels (254/285 frames with any clip have a larger CFA-site
fraction, as expected). 98 frames with no reconstruction authority still
report the requested method; that early return is left alone.

**Memory planner.** The planner still cannot see the floor without a
decode (Option C: keep the worst-case CFA reserve). It *can* see
photometric interpretation, which it already reads for dimensions.
LinearRaw Expert RAW never runs `reconstruct_cfa`, so ten 50 MP files
(the "200 MP" DNGs — 8160×6120 from the 200 MP sensor) no longer reserve
the harmonic 64 B/px they cannot spend. They budget as Current (2.667 GiB
instead of 5.644 GiB) and a mixed batch takes the max per-file cost: 24
MP Bayer Harmonic (2.782 GiB) binds, `--jobs auto` stays 3, and those
files can join a batch that used to refuse them. No rendered pixel
moves.

### Midtone/shadow contrast measured against 111 camera pairs — no change ships

The standing "our curve sits ~2× above reference renderers below the
highlight end" hypothesis (from a Windows Photo Viewer comparison of
_DSC1289) was resolved by measuring both renderings of 111 RAW+JPEG
pairs across six sets with one code path. Against the paired **camera
JPEGs** — the reference the regression gate names — the midtone lift
does not exist: median dEV(p50) is −0.01 EV, and on _DSC1289 itself our
p50 is 92 vs the camera's 89 (WPV renders it at 49). What is systematic
is a +0.44 EV shadow-toe lift on Sony sets (the camera crushes deep
shadows harder; the Samsung phone JPEG inverts the sign) and −0.22 EV at
p95, the already-recorded white-shoulder divergence. The one global
lever — `black_output_linear`, set by eye in the initial commit — was
halved and corpus-gated: it moves only the toe (p05 −0.17 EV median,
p50/p95 untouched) but pushes 21 already-matched-or-darker frames
further from the camera, night frame _DSC1253 across four percentiles.
Decision: keep the current placement; the retained shadow detail is
deliberate archival behaviour and Sony's toe treatment is scene-adaptive
vendor tone. Evidence, A/B sheet and measurement code in
`docs/evidence/midtone-toe-corpus-20260827/`; ledger records
`evidence.midtone-toe-corpus-20260827` and
`decision.midtone-and-shadow-placement-stays`. No pixel moves.

### Harmonic highlight fix: the support blend's base is neutralized like its target — `archive-auto-v8`

Sibling of the v7 fix below, found by probing the residual pink patch in
_DSC1282's canopy sky. v7 neutralized the heterogeneity guard's *target*
but the recomposition still started from the raw clipped floor, and the
blend only travels `luminance_support` of the way from base to target —
so any cell with partial colour-line support (~0.55 on the patch) kept
the remaining fraction of the floor's magenta. A second mechanism
compounded it: the neutral luminance (mean of the harmonic channels) can
sit below a channel's own white-balanced clip floor, and the per-channel
floor clamp then re-injects clip chroma asymmetrically. The base is now
given the same coherence blend as the target, anchored to the
*least-commitment neutral* — the largest white-balanced floor, the
dimmest neutral consistent with what the clipping already proves — and
the neutral luminance is clamped to it. Coherent components remain
unchanged in the coherence→1 limit and output ≥ floor still holds.

Measurements: the _DSC1282 patch's magenta index drops 17.2 → 2.5
(camera JPEG: 2.4). Across all 58 raw_3rd_batch files, 33 render
byte-identical; the 29 changed paired frames improve from mean
|magenta − camera| 8.34 → 6.17, with every visually checked mover better
(_DSC1251's magenta twilight sky 31.9 → 9.2, camera 2.6). _DSC1288/1289
barely move (<0.8% of pixels) — their broad faint lavender was
root-caused separately as *faithful rendering* of genuinely blue-violet
unclipped sky (CFA-probed B/R 1.43 under as-shot WB) that the camera's
much stronger highlight-to-white shoulder converges to white; that is a
look decision, not a solver defect (see
`docs/PURPLE_SKY_PROBLEM_SCOPE.md`; candidate clip-gated white path on
branch `fix/lavender-cast`, not merged — it fails the BlueRamp synthetic
gate by discarding correctly reconstructed blue highlights). A
regression test pins the partial-support incoherent case. Because
default rendered pixels move on clipped frames, the unattended profile
advances to **`archive-auto-v8`**.

### Harmonic highlight fix: the heterogeneity guard falls back to neutral, not to clipped chroma — `archive-auto-v7`

Root cause of the magenta/pink false colour the raw_backlit batch exposed
(and, the corpus A/B then showed, of the long-standing pink-patch sky
defect): `joint_log_chromaticity`'s region-global heterogeneity guard
attenuated its output toward the **clipped floor**, whose chroma is the
clipping order of the sensor (G saturates first → magenta after white
balance), not the scene. On mixed-colour components — door and window
openings, sky through canopy — `component_coherence` collapses to ~0.13
and whole regions kept clipped chroma even though the harmonic colour-line
stage had already reconstructed them correctly (probed: G 1.75 predicted,
1.15 after the guard, ~1.71 true). The guard's fallback target is now
neutral chroma at the harmonic luminance; its discount of the joint chroma
is unchanged, and coherent components are unchanged in the coherence→1
limit.

Measurements: on a 16-frame clipped/sky A/B every changed frame improves
and coherent frames are stable (cloudy-sky and sunset frames 0.00%
changed); the purple-sky question's patch population (_DSC1282/1283/1290)
clears while the broad faint cast (_DSC1288/1289, a different cause) is
untouched; the night batch's blown screen renders neutral instead of
violet. 366 lib + integration tests pass; repeated `--jobs 8` runs
identical. Because default rendered pixels move on clipped frames, the
unattended profile advances to **`archive-auto-v7`**. Evidence:
`docs/evidence/harmonic-neutral-fallback-20260827/`. Diagnostics that
found it (env-gated, zero cost when off): `RAW_AUTOTUNE_HIGHLIGHT_DEBUG`
solver-stage dumps, `RAW_AUTOTUNE_PROBE_XY` / `RAW_AUTOTUNE_PROBE_GRID`
numeric probes.

### `--scene-classify`: the CamSDD classifier runs in the pipeline, fused into a `scene_lighting` verdict (observational)

New opt-in flag: `scene::infer_classifier` runs `camsdd_resnet50_192.onnx`
on the existing semantic proxy's content region, letterboxed to 288×192
with a PIL-parity antialiased triangle resample — the exact preprocessing
the domain-adaptation fine-tune saw — and records the full 30-way softmax
distribution, top-3 and entropy in `scene.classification`. A fused
`scene_lighting` block (schema 26) applies the plan's corroboration rules:
backlit = classifier ∧ EV split ≥ 1.25 EV (above the corpus p99 of 1.11,
n=258), indoor = classifier ∧ C5 CCT < 3800 K (inside the measured
tungsten/daylight gap), night stays with the authoritative
`low_light_score` (actionable exactly at the night map's 0.2 ramp), macro
caps at observed pending EXIF corroboration; the hand review's Tier-C
classes are never fused. Export gained a Flatten→Reshape rewrite because
lege-gpu lacks Flatten shape inference (value-identical at batch 1).

Measurements that justify it: parity with the training venv on the
raw_backlit proxies is top-1-identical with worst |Δp| 0.0064 (golden
fixture: `tests/fixtures/camsdd/`); flag-off summaries byte-identical to
the pre-change HEAD binary over an 18-frame mixed sample; repeated
`--jobs 8` flag-on runs identical; 366 lib + integration tests, clippy
clean. On the new paired `raw/raw_backlit` batch the fusion is honestly
quiet on backlit (the classifier correctly reads the ajar-door scenes as
Indoor 0.58–0.87 and the bright region is central, so the EV split is
negative) — and the batch's real defect is spatial-highlight false
colour: both spatial estimators paint the clipped exterior foliage
pink/magenta while `--highlight-method current` nearly matches the camera
(`docs/evidence/phase4-backlit-20260827/ablation-grid.png`). That
finding, not a tone policy, is what these frames put first in phase 4.

### `--illuminant`: the C5 estimator runs in the pipeline (observational)

New opt-in flag: `src/illuminant.rs` builds C5's 4-plane log-chroma
histogram stack from a **pre-white-balance** 384×256 camera-RGB proxy
captured inside `color::develop` — one step later the illuminant being
estimated has been divided out, which is why the existing post-WB semantic
proxy could not be reused. The lege-gpu session runs the ONNX heads
(CPU-pinned by design), and Rust owns the application step: a hand-rolled
64-point radix-2 FFT circular convolution (0.4 ms), softmax expectation,
then camera-RGB → XYZ via the file's calibration matrix (deliberately not
`cam_to_working`, whose row normalization would silently return the
camera's own neutral) → CCT + Duv via the existing Robertson code in
`dngcolor.rs`. Sidecar gains an optional `illuminant` block (schema 25
when enabled; byte-identical otherwise — verified against the pre-change
HEAD binary over 21 frames).

Measurements that justify it: golden fixtures match the Python reference
to 1.9e-9 (chroma histogram) and 5e-6° (illuminant); on the new paired
`raw/indoor_tungsten` batch the tungsten cluster (2936–3398 K, negative
duv) separates from the daylight corpus control (4339–7941 K) with zero
overlap, and `as_shot_angular_error_deg` spans 0.9–12.1° — the estimate
is not a read-back of the camera's neutral. ~80–130 ms/frame when on,
zero when off; repeated `--jobs 8` runs identical. Full table:
`tools/scene_models/c5-acceptance-20260826.md`. lege-gpu gained one
additive `ModelTarget` (`chroma_histograms`, a histogram stack, not an
image); the four graph-prep rewrites C5 needed (constant lifting,
Gather→Slice, edge-Pad, ReduceMean split) live in `prepare.py` on the
export side.

### C5 illuminant estimator ported to ONNX (Model B, phase 2)

`tools/scene_models/c5_port.py` exports the neural half of C5 (Apache-2.0,
mahmoudnafifi/C5) — the encoders/decoders that emit the CCC filter and bias
from a 1×7×4×64×64 log-uv histogram stack — as
`models/artifacts/c5_m7_h64.onnx`. The FFT application step stays outside
the graph (lege-gpu has no FFT; on a 64×64 histogram it is cheap Rust-side
post-processing). Three unsupported ops were decomposed numerically
faithfully (LeakyReLU→PRelu, InstanceNorm→ReduceMean/Sub/Pow/Sqrt/Div,
cross-pool ReduceMax→chained Max): worst torch-vs-ONNX gap over 30
inferences is 0.0001° end to end. Determinism decision, measured: upstream
feeds six *random* sibling images as extra context, which would break the
"a file develops identically alone or in a batch" invariant; duplicating
the frame's own histogram scores 3.22° mean angular error on the 30
in-repo IMX135 ground-truth frames vs 3.25° with sibling context — the
deterministic mode costs nothing. 17.8 ms CPU per frame. Rust-side
histogram + CCT recording is the remaining half
(`@raw-autotune.work.port-c5-illuminant-estimator`).

### CamSDD scene classifier: hand review closes the training loop

The user reviewed all 384 corpus predictions class by class
(`@raw-autotune.observation.corpus-per-class-precision-hand-review`),
producing per-class *precision on our domain* — the number CamSDD accuracy
can't provide. Trust tiers now on record for phase-4 policy wiring: Indoor
catches every true indoor frame but runs ~50% precision (C5 CCT
corroboration is mandatory, as the plan's §4 already required — now
quantified); Kids/Underwater/Computer_Screens/Snow are blocklisted from
gating anything (all Snow verdicts on this corpus were pale-scene false
positives); Macro, Food, Text_Documents, Night_shot and the outdoor
classes are precision-clean enough for mild render/encoder hints.

Two consequences landed immediately. Gate 2 was re-authored to the metric
the Rust mapping layer actually consumes — per-policy-class **top-3 recall
≥ 95%** (top-1 ≥ 80% floor) — because argmax is single-label by
construction while real frames belong to several classes; the shipping
model passes (worst policy top-3 95.0%, worst top-1 87.5%). And the one
hand-review-caught mislabel among the 44 training pseudo-labels (a
snowless winter road labeled Snow) was dropped; retraining on the reviewed
43 (`runs/adapt1`) recovered the full 97.50% CamSDD baseline that the
mislabeled round had dipped by one image. `camsdd_resnet50_192.onnx`
re-exported from adapt1, op screen clean. Details in
`tools/scene_models/TRAINING.md`.

### `--dump-scene-proxy`: the semantic proxy becomes inspectable

New diagnostic flag (requires `--semantic`): writes the 512-px semantic proxy's
content region as an sRGB PNG per file — the exact pixels every scene model
sees, produced by `scene::build_proxy` itself rather than a re-derivation that
could drift. Off by default and diagnostic-only, so rendered output is
untouched by construction; clippy and the full test suite pass.

First use (2026-08-26): dumping all 384 corpus RAWs for the CamSDD classifier's
domain-adaptation and observational phases (`tools/scene_models/TRAINING.md`).
The run immediately produced a load-bearing negative finding, recorded as
`@raw-autotune.observation.night-invisible-in-fixed-tone-proxy`: the fixed
neutral analysis tone renders high-ISO night/dusk frames at normal brightness,
so "night" is not visually present in classifier input — empirical confirmation
that `low_light_score` must remain the sole night authority.

### The archive profile stops solving highlights it has no highlights to solve

`archive-auto-v5` ran the harmonic estimator on every Bayer frame. Almost all of
that estimator's cost is full-image work — `build_grid`, `build_pyramid`,
`pyramid_prediction`, the sensor-knee pass — and none of it scales down when the
frame has nothing clipped, so a clean frame paid the whole bill for a result the
post-demosaic `current` estimator would have produced.

`reconstruct_cfa` now declines the solve when the clipped-CFA-site fraction is
below `DEFAULT_SPATIAL_CLIPPED_FLOOR` (`1e-5`, about 240 sites on a 24 MP
mosaic) and *reports* `current`; `color::develop` reads the reported method
rather than the requested one, so the declined frame takes the whole `current`
path. `--spatial-highlight-floor` is the control and `0` always solves. The
unattended profile advances to **`archive-auto-v6`** because this deliberately
moves default rendered pixels.

Measured on 29 Sony A7C ARWs (every ninth file of `raw/arw`, `--dry-run
--jobs 4`):

| | floor at 1e-5 | floor at 0 |
|---|---:|---:|
| wall clock | **1:07.5** | 1:26.9 |
| summed per-file `elapsed_ms` | **136,790** | 150,085 |
| peak RSS | 2,701,532 KB | 2,749,016 KB |
| frames declined | 6 of 29 | 0 |

8.9% of total CPU time, 0.4 to 0.6 s per declined frame. **The saving is
bounded and that is the honest headline**: cost is dominated by the heavily
clipped frames, which correctly still solve — `_DSC1135.ARW` at 9.5% clipped
takes 45.8 s, against 0.5 s for a frame with no clipped sites at all. This makes
a clean batch cheap; it does not make a clipped batch cheap.

Two properties were checked on real files rather than argued. Rendering
`_DSC0883`, `_DSC0928`, `_DSC0937`, `_DSC1000`, `_DSC1045` and `_DSC1099` (all
zero clipped CFA sites) three ways gives output **byte-identical to
`--highlight-method current`** and different from `--spatial-highlight-floor 0`;
`_DSC1126` (1552 sites, 6.4e-5, above the floor) is byte-identical to
`--spatial-highlight-floor 0` and different from `current`, so the floor does
not touch a frame that clears it. On `_DSC0883` the change is 153 of 30,984,192
16-bit samples, 0.0005%, maximum single-sample delta 18529/65535.

The floor is set conservatively rather than swept. Its supporting corpus
measurement is `docs/HDR_EVALUATION.md`'s clipped-channel census over all 58
files of `raw/raw_3rd_batch`: the two-or-more-channel fraction has a median of
0.0003%, a p90 of 1.9% and a max of 12.4%, and the frames independently flagged
by eye as having a highlight defect are the nine above 1% — three orders of
magnitude clear of the floor. That census counts a different population than
this floor does (pixels with 2+ channels clipped, against CFA sites at or above
`VALID_CONFIDENCE_MAX`), so the margin is indicative, not exact.
`raw-autotune.question.spatial-highlight-floor-not-swept` records the gap.

`memory.rs` still reserves the harmonic method's 64 bytes per pixel when it
sizes `--jobs`. It cannot use this gate: the planner runs before any file is
decoded, so it cannot know which frames will decline. Peak RSS falls in practice
on a clean batch; the planned worker count does not.

### The face detector is gated off

`--semantic` ran YuNet on every frame. It has never found a face: zero true
positives over the 74-image corpus, and the corpus's only person response was a
low-confidence false positive on a faucet still life. Nothing consumes the mask
— no exposure policy, no encoder ROI — so the run was spending an ONNX session
per frame to write an empty plane.

`--semantic-faces` (`RenderOptions::semantic_faces`) turns it back on;
`scene::FACE_DETECTION_DEFAULT` is false. `RegionMasks::blank()` already seeded
an empty `Face` plane, so the sidecar shape is unchanged: a default `--semantic`
run still reports all nine region kinds, and only `models` is one entry shorter.
Verified on `expertraw.dng`.

Gated rather than deleted. The model stays prepared and pinned in
`models/manifest.json`, and the honest reading of the corpus result is "this
detector, at this 512 px letterboxed proxy, on this corpus" — the proxy size is
a plausible cause on its own and has not been ruled out.

### The in-memory API carries EXIF, ICC and its colour space

`render_file_rgb16` used to return pixels and a report, so an embedding encoder
had to reopen the source RAW to recover EXIF and had to *assume* sRGB.
`RenderedRgb16Image` (and `RenderedImage`) now also carry:

- `color_space: metadata::OutputColorSpace` — the output encoding, stated. Note
  this is **not** `--working-space`: `WorkingSpace` selects the space the
  intermediate stages compute in and `WorkingSpace::to_display` converts back to
  sRGB primaries before the tone curve, precisely so the working space cannot
  change the rendering. So the answer is `Srgb` in every current configuration,
  which `output_colour_space_is_srgb_for_every_working_space` pins. The
  `Rec2020` variant and its profile exist because the consumer has to signal
  something explicit rather than assume, and because the day an output-referred
  wide-gamut path lands the signal is already there.
- `exif: Option<Vec<u8>>` — the bare EXIF TIFF structure, no `Exif\0\0` header
  and no APP1 framing, offsets relative to the buffer, orientation normalized,
  dimensions the rendered ones. It comes from `SourceMetadata::exif_payload`,
  the same and only builder `output.rs` uses, so there is no second EXIF path to
  drift.
- `icc: Option<Vec<u8>>` — the generated matrix-shaper profile for
  `color_space`, byte-identical to what the file writers embed.

`RenderOptions::metadata` (default true, mirroring `--no-metadata` inverted)
turns both off and skips the extra metadata parse. All three fields are
additive; a consumer reading only `width`/`height`/`data` is unaffected.

`build_srgb_icc_profile` is generalized to `build_icc_profile(primaries, white,
description)`; the sRGB bytes are unmoved, which
`icc_profile_is_cached_and_stable` and `icc_colorants_are_the_derived_srgb_matrix`
both still pin.

### Joint raw-domain log-chromaticity reconstruction

One estimator now owns chromaticity across the complete connected component
spanning one-channel- and two-channel-clipped Bayer quads. Chromaticity is no
longer handed from raw harmonic reconstruction to a second post-demosaic
`(u'v')` transport model on only the two-channel side, which was the source of
the visible `1<->2` clip-state discontinuity in skies;
`transport_spatial_chromaticity` is retained only as an internal ablation.
`joint_log_chromaticity` solves one edge-aware two-dimensional field per
affected component from all three pairwise constraints `log(R/G)`, `log(B/G)`
and `log(R/B)`, weighted by continuous trust `t_c=(1-c_c)^2`, with the harmonic
result demoted to a weak initialization prior. Measured channels remain lower
bounds, and confidence `0` and strength `0` remain exact no-ops.

Measured on `_DSC1289`: rendered output moves by 0.286% RMSE against the
previous estimator, and connected regions rise from 268 to 399 at an unchanged
623,593 clipped CFA sites. Peak RSS on a 24 MP frame at `--jobs 1` rises from
~992 MB to ~1324 MB, so `HighlightMethod::Harmonic`'s batch-planner reserve
moves from 48 to 64 bytes per pixel; the previous value would have let the
memory gate admit roughly 1.3 GB of unaccounted footprint at `--jobs 4`.

Follow-up review hardens only the joint estimator's evidence-free edges. A cell
with neither pairwise data nor meaningful neighbour coupling is bounded by its
component's measured log-chromaticity envelope, and an unfitted partial channel
cannot import unsupported luminance. Continuous application below the former
0.5 confidence gate remains intentional. Fractional spatial strength, though
still rejected by the public CLI/API, is now defined internally as one blend of
the complete full-strength knee-plus-spatial target instead of compounding the
strength across both stages.

### Joint chromaticity solve: same output, 42% less wall clock

`joint_log_chromaticity`'s Jacobi sweep recomputed roughly thirty
transcendentals per cell on every one of up to `SWEEPS` (160) passes — five
`log_chromaticity` calls and four `exp`/`sqrt` groups — although only
`current_uv[n]` varies between sweeps. The observed chromaticities, trust
products, matrix entries and spatial weights are now computed once per region
into a `CellSystem` and reused, with accumulation order preserved. That pass
writes nothing and regions are connected components, so it also parallelises;
`with_min_len(256)` keeps small regions sequential.

`continuous_luminance_support` scanned each region's padded bounding box six
times (3 targets x 2 guides), but its weight is symmetric in `(target, guide)`
and `covariance^2 / (var_x * var_y)` is invariant under swapping x and y, so
three of the six scans computed a bit-identical `f32`. It now evaluates each
unordered pair once.

`solve_region_direct` gated on `region.cells.len()` before checking the
per-channel unknown count. Since `regions()`' `affected` predicate widened,
regions carry many trusted cells that are not unknowns, so a region whose
system fits comfortably could be pushed into the 300-sweep iterative fallback
on padding alone. The guard now bounds the widest per-channel unknown count,
which is what the constant names. `reconstruct_cfa` also made two separate full
passes over 24 M samples to compute two counts from the same per-sample
confidence; they are fused into one.

Measured on `_DSC1289` at `--jobs 1`: 35.56 s to 20.75 s wall clock, peak RSS
1,324,112 KB to 1,334,208 KB (the per-region `CellSystem` transient, +0.4%, so
the 64 bytes/pixel reserve still holds). The rendered JPEG is byte-identical
(same MD5) and the summary sidecar is identical apart from the output path —
including `solver_fallbacks`, so no region changed solver path on this frame.
The direct-solve change can still move output on a frame with a region under
the unknown cap but over the cell cap; that did not occur here.

### Corrections to the joint chromaticity estimator

Review of the above found three defects, fixed here.

The Jacobi sweep published each region's result by swapping the whole
`current`/`next` buffers, while writing only the current region's cells. A
finished region therefore read back as either its converged or its
one-sweep-stale field, decided by the parity of the sweep counts that later,
unrelated regions happened to take — regions that share no 4-neighbour with it
and cannot legitimately affect it. The sweep now copies back only its own
cells. `joint_chromaticity_does_not_depend_on_the_order_of_other_regions` is
the regression: its two-blob fixture converges in 82 and 75 sweeps, and the
odd count makes the old code fail on reversed region order.

`apply_sensor_knee` scaled its lift by clip confidence, which is exactly `0`
below `CLIP_RAMP_LOW` (0.92) while the stage's own range starts at `KNEE_LOW`
(0.80) — so the correction that exists to invert a smooth sensor shoulder was
disabled across most of that shoulder and applied at a fraction of an analytic
inverse above it (0.44 at raw 0.95). Confidence is now honoured as a veto on an
explicit per-site zero, not as a scale; `accepted[c][bin]` remains the evidence
gate and `strength` the only continuous scale. On the knee fixture the old
behaviour gives an inverse RMSE of 0.041 against the stage's 0.003 gate; the
existing test had been passing an all-ones confidence map, which forced full
authority and hid it. The stage was inert on the Sony corpus either way, since
`KNEE_MIN_VOTES` rejects the fit on a hard-clip sensor.

`clip_transition_metrics` pushed a pixel's same-state neighbour distances once
per boundary pair that pixel took part in, and counted a pair whose members
were both endpoints from both directions. That weighted the same-state baseline
toward the transition, where chroma steps are largest, inflating the
denominator of the `<= 1.25` ratios the sky gates assert on. Same-state pairs
are now deduplicated before the percentile.

Two tests that named behaviour they did not reach were rewritten.
`zero_confidence_and_zero_strength_are_exact_no_ops` fed a flat buffer, which
tripped `reconstruct_cfa`'s early return in both of its cases, so it proved
only that the early return works; it now runs on a clipping ramp that
demonstrably moves at full strength and asserts the per-pixel invariant against
a mixed confidence map. The final-checkpoint test never called
`dump_final_diagnostic`; the dump path is now asserted against the file the
function actually writes, and the older assertion is renamed to what it
covers.

### Scene-model pack (perception, no render change)

`tools/scene_models/` fetches and rewrites the first perception graphs for
`lege-gpu` instead of ONNX Runtime. YuNet FP32 prepares as a `scene_image`
NCHW graph (Conv/Relu/MaxPool/Resize nearest only) and runs on
`lege-gpu::vision::OnnxSession`, preferring its shared wgpu executor with the
CPU reference retained as fallback. MobileOne-S0 and the Cityscapes /
COCO-VOC LR-ASPP candidates are exported the same way. Weights stay in
`models/artifacts/` (gitignored); hashes and licenses live in
`models/manifest.json`. `--semantic` records observational masks, scores, and
model provenance without changing rendered pixels.

### Harmonic highlight reconstruction is now automatic

The visually accepted harmonic estimator is now the unattended highlight path
for the CLI, interactive front-end, public batch entry point, and in-memory API.
The versioned profile advances directly to `archive-auto-v4`; `archive-auto-v3`
identified a rejected, never-shipped compression-ratio experiment and is not
reused. Automatic harmonic reconstruction runs at its required strength `1.0`.
The previous per-pixel estimator remains available explicitly with
`--highlight-method current`.

The accepted spatial-chromaticity footprint begins at the historical 75% area
support boundary and fades inward to full correction at 88%. It therefore never
enters the mixed leaf/sky band that produced coloured gradient tendrils in the
interim 50-75% ramp. Full-resolution review of `_DSC1283`, `_DSC1289`, and
`_DSC1290` accepted this conservative result for automatic use. The compression-
aware ratio exponent remains `1.0`, and exact external lens profiles remain
opt-in; neither rejected experiment is bundled into this promotion.

### First-principles highlight reconstruction experiments

The CLI has `raw-pyramid` and `harmonic` highlight methods. Both run on the
normalized RGB Bayer mosaic before production demosaic, retain measured sites
exactly, treat clipped readings as lower bounds, and preserve the original raw
confidence map for renderer uncertainty. Harmonic is now automatic;
`raw-pyramid` remains an experimental control. Spatial methods require
`--highlight-reconstruction 1` and reserve method-specific memory in the batch
planner.

The raw-pyramid baseline uses clipping-aware, renormalized five-tap Gaussian
levels and reconstructs missing channels from coarse colour scaled by surviving
high-resolution channels. The harmonic experiment adds eight-connected region
handling, local one/two-guide affine colour fits with R² and slope gates,
anisotropic obstacle-constrained transport, sensor-knee inference, a separate
fully clipped luminance dome, and bounded f64 sparse Cholesky solves through
the MIT-licensed pure-Rust `faer` crate with a deterministic iterative fallback.

`synthetic.rs` now carries an analytical scene-to-camera-to-RGGB bench instead
of judging reconstruction in camera RGB alone. It renders unclipped truth and
clipped candidates through the production demosaic, colour matrix, exact tone
shoulder, chroma and gamut checkpoints, then measures linear/OKLab RMSE,
clip-boundary colour and hue errors, edge energy, false colour, luminance
reversals and fully clipped peak recovery. Fixtures include neutral and blue
ramps, an intensity-dependent sky, correlated and independent detail, a
foliage/ridge occluder, coloured highlights, a radial clipped core and an
analytic sensor knee.

The harmonic fit now rejects two-guide regressions whose predictors are
effectively collinear, and high-gain colour fits softly stop extrapolating once
a surviving channel moves beyond three measured guide spans. This is an
abstention rule, not a colour guess: it keeps fully clipped dome reconstruction
separate and prevents a spatially changing sky from turning one valid channel
into an unbounded green/blue lift.

### Highlight chromaticity transport stays inside an area-filled region

The post-demosaic u'v' transport historically required three quarters of a
pixel's 5x5 neighbourhood to be underdetermined. An interim 50-75% outward fade
improved aggregate boundary statistics but allowed the correction to follow
mixed leaf/sky structures, drawing implausible coloured gradient tendrils across
real skies. Visual review rejected that topology despite the scalar gains.

The accepted fade instead begins at the historical 75% boundary and grows
inward to full correction at 88%. Pixels outside the prior trusted footprint
remain untouched, while the correction no longer switches immediately to full
strength just inside it. An isolated near-white speckle remains unsupported and
unchanged.

The accepted three-frame render transports 897,408 pixels on `_DSC1283`, 9,761
on `_DSC1289`, and 387,664 on `_DSC1290`. The trusted hard-75 baseline remains
byte-identical to the earlier selected render; the 75-88% candidate changes only
the already-qualified interior fringe.

Two related changes were implemented, measured and rejected rather than shipped.
Discounting a cell's measured boundary data by luminance, so a cell straddling
an occluder asserts less, moved fixture hue error 12.28 to 12.67 degrees.
Weighting the bilinear field sample by luminance affinity, so an occluder cell
could not donate colour to sky one cell away, moved it to 16.56 degrees: picking
donors by luminance starves a boundary pixel of its nearest evidence, and the
weighted-Laplace solve has already decoupled across that edge. The residual thin
fringe at the immediate occluder edge is therefore not a chromaticity-transport
defect and is not pursued as one. The rejection is recorded at the sampling
function so it is not retried.

The stage is automatic under `archive-auto-v4`; `--highlight-method current`
selects the previous compatibility path.

### Exact lens profiles and compression-aware highlight color are opt-in

Sony ARW files do not carry DNG `OpcodeList3`, so the previous lens stage did
nothing on the ILCE-7C frames even though production converters correct the
recorded lens. `--lens-correction` is now `embedded` (the unchanged default),
`profile-exact`, or `off`; the old `--no-lens-correction` spelling remains an
alias for `off`. The opt-in arm uses the exactly pinned Lensfun 0.7.0 database,
requires one canonical camera/lens match, and applies distortion plus transverse
chromatic-aberration coordinates without vignetting or fuzzy selection. In this
opt-in external-profile path, RGB and the per-channel raw clip-confidence planes
follow the same geometry. Embedded DNG confidence behavior stays unchanged so
the default renderer remains stable.

On `_DSC1289`, the Sony FE 24mm F2.8 G profile reduces the edge-localized purple
mask from 0.59% to 0.34%, but the broad sky green deficit moves only 13.8% to
13.6%. This confirms that optical fringing was real but not the whole cast.
`--highlight-color-ratio-exponent` therefore exposes the Mantiuk-style second
experiment: it raises color/luminance ratios to an exponent only where the tone
curve is actually compressing, then renormalizes to preserve mapped luminance.
The default `1.0` is an exact no-op; with the paper's `0.6`, the same profiled
frame reaches a 7.6% sky green deficit while ground exposure is unchanged and
sky exposure moves by -0.02 EV.

The experiment is not promoted. Across all 58 third-batch frames, decoded-JPEG
hard clipping rose from a 0.204% maximum to 3.178%, and the maximum near-white
share rose from 2.0% to 28.0%. The ratio exponent therefore remains `1.0` by
default and exact profiles remain explicitly opt-in. The result separates two
effects rather than hiding either: the optical profile helps edge-localized
purple, while compression-aware ratios help the broad cast, but this particular
distortion/TCA plus `0.6` configuration fails the batch highlight gate.

A later re-evaluation of the ratio exponent by itself improved green-deficit,
near-white, and paired-saturation summaries, but visual review rejected it as a
default: the skies still carried implausible coloured gradient tendrils. Scalar
chroma and clipping metrics are therefore not promotion evidence without a
credible sky topology. The closest current result remains the opt-in harmonic
render in `output-tests/20260809-191941-p0800/harmonic-spatial-chroma/`, which is
the baseline for further estimator tuning.

Lens-profile resampling also prompted a memory-safety gate. It reserves another
16 bytes per pixel in the job planner, the planner now uses only half of
`MemAvailable`, and even an explicit numeric `--jobs` request is capped to the
safe concurrency instead of being allowed to invoke the OOM killer. One
full-resolution profiled `_DSC1289` measured 1,066,236 KiB peak RSS; the planner
budgets 1.69 GiB for that 24.3 MP frame.
If half of current `MemAvailable` cannot cover even one conservatively budgeted
frame, processing now stops before decode with the required and available
amounts instead of deliberately risking the OOM killer.

### Blown skies rendered as dark taupe blobs with posterized edges

A batch over `raw/raw_3rd_batch` came back with the white-blowout defect not
fixed but inverted: on `_DSC1283` the fully blown sky between the leaves came out
a flat dark taupe, ringed along every branch and leaf edge by a filigree of near
white, with hard contours between them. The most-clipped pixels in the frame were
rendering as the *darkest* ones.

Three separate faults, all introduced by `ff74d3b`, compounded into that.

**The near-white anchor was gone.** `da23c5f` had replaced the survivor anchor
with one taken over *all* channels once two or more clipped, which is what put a
blown pixel on a single white-balanced level and removed the lavender cast
(measured green deficit 37.5% → 0.0% on this frame). `ff74d3b` replaced that rule
with a local chromaticity prior `q` and a least-squares intensity solve, and the
solve has no defined answer where it is needed most. Inside a large blown region
there is no unclipped neighbour within the search radius, so `q` falls back to
the mean log-chromaticity of the whole frame — vegetation, on a landscape. The
fully-clipped arm was worse still: with no trusted channel it divided by
`white_balance[0]`, red's coefficient, whichever channel was actually the
brightest, then throttled the blend to 0.35. Measured on the decoded raw, a
fully-clipped `_DSC1283` sky pixel came out of reconstruction at camera
`[255, 227, 255]` — green a third of a stop low, which is the original cast at
about half amplitude.

**The renderer then hid that cast by darkening the pixel.** `tone.rs` multiplied
`chroma_scale` by `1 − u·0.85`, and since `u` is the mean of three per-channel
confidences whose ramp (0.92→0.985) is narrower than the noise at clip, `u` is in
practice quantized to {0, ⅓, ⅔, 1}. The multiplier therefore took four values —
1.0, 0.72, 0.43, 0.15 — with nothing in between, and the chroma operation
interpolates each channel toward `mapped_luminance`. At 0.15 a pixel collapses
onto its own tone-mapped luminance. For the magenta pixel above that luminance is
0.46 linear, because the curve is driven by the brightest channel and green is
crushed: sRGB 184, the taupe. Its 2-clipped neighbours kept enough channel
excursion to clip to white. That is the whole of the posterized ringing — three
chroma regimes side by side wherever the demosaic mixed clip states, which is
every foliage edge.

**And the diagnostics could not have caught it**, because `--dump-stages`
carried its own hand-copied transcription of the render maths, `synthetic.rs`
measured continuity as a *hue* step (an angle about the achromatic axis, which
swings by radians for an invisible move when a sky passes through neutral — the
0.42 rad it flagged sits at chroma 0.012), and the unit tests that pinned
`da23c5f` had kept their names and docstrings while their bodies were relaxed to
"spread should not grow much".

The fix restores the anchor rule and makes it continuous properly, rather than
replacing it:

* `highlight::near_whiteness` is the **second-largest** of the three clip
  confidences — the continuous form of "two or more channels are at the clip
  point". It drives the anchor (each channel contributes its white-balanced value
  at weight `1 − c·(1 − n)`, so a survivor always counts in full and a clipped
  channel's own value counts only as far as the pixel is near-white), the
  strength (`strength + (1 − strength)·n`), and each channel's share of the lift
  (`× c`). At `n = 0` and `n = 1` this is exactly `da23c5f`, which is why every
  one of that commit's original assertions is back verbatim and passing, including
  the two exact-equality ones the rewrite had weakened.
* The `q`/`s*` solve and its sequential `O(W·H·r²)` neighbourhood scan are gone.
* `tone.rs` withholds the saturation *boost* on reconstructed pixels —
  interpolating `chroma_scale` back to `unboosted_scale`, the same floor the
  headroom cap already uses — instead of scaling it toward zero. Withholding an
  opinion cannot darken a pixel; imposing the opposite one can, and did. The
  display-brightness proxy `ff74d3b` had added alongside it is removed: it fired
  on every bright pixel in the frame, reconstructed or not, and the raw-domain map
  is the signal that was wanted.
* `dump_gamut_diagnostics` now calls the renderer (`render_pixel_stages` returns
  the pair either side of `compress_gamut`) rather than reimplementing it, and
  `synthetic.rs` measures the largest adjacent step as Euclidean distance in the
  OKLab `(a, b)` plane, which is defined through neutral.

Measured on `_DSC1283`, over the 1200×800 crop at `+300+50` that shows the
defect, by clipped-channel count:

| cohort      | share | after reconstruction | before      | after       |
|-------------|-------|----------------------|-------------|-------------|
| 0 clipped   | 66.8% | (untouched)          | 157/175/179 | 156/175/179 |
| 1 clipped   |  9.0% | `[232, 255, 255]`    | 206/210/227 | 197/226/243 |
| 2 clipped   | 14.6% | `[246, 256, 256]`    | 205/203/214 | 219/252/249 |
| 3 clipped   |  9.6% | `[255, 255, 255]`    | 184/175/181 | 253/253/253 |

The fully-clipped cohort is neutral in the raw domain again and renders as white
rather than as the darkest thing in the frame, and rendered brightness is now
monotone in clip count instead of inverted, which is what removes the contours.
Across the 58-frame batch the output's own `near_white_fraction` goes from a
median of 0.05% and a maximum of 1.0% to 1.28% and 24.8% — a frame with 16% of
its pixels at the sensor's clip point had been rendering with 0.03% of its output
anywhere near white. No frame hard-clips: the largest output `clipped_fraction`
over the batch is 0.00028. `colourfulness` rises from a median of 35.9 to 37.1,
which is the chroma the collapse was removing; `exposure_ev`, `luminance_entropy`
and `average_gradient` are unmoved, so the tone curve and the exposure decision
did not shift.

Regression gate: 284 lib tests plus the integration suites pass, clippy is clean
(`--lib --bins --tests`), `cargo fmt` is clean, and the batch is byte-identical
between `--jobs 6` and `--jobs 8`. With `--highlight-reconstruction 0` the render
matches the `da23c5f` baseline to a mean absolute difference of 0.0000 and a
maximum of 30 counts on 0.02% of pixels of the worst frame; that residual is
`ff74d3b`'s Oklab perceptual gamut mapping, which is a separate and deliberate
change to `compress_gamut` and is kept. Against the *pre-fix* working tree the
same path moves by 2.06% of pixels, which is the display-brightness proxy being
removed. Reconstruction also stopped dominating the run: `_DSC1283` renders in
2.3 s rather than 27 s, and the whole 58-frame batch in 42 s.

What is left on these frames is not this module's: on `_DSC1289`, 1.15% of the
sky is still faintly lavender, and 99.2% of those pixels are *unclipped* — real
recorded colour, not a reconstruction. The purple band along the ridge silhouette
in `_DSC1283` is the same, 95% unclipped: fringing at a high-contrast edge, which
the taupe was previously covering up.

That residual is now handled by the existing highlight-desaturation shoulder,
without pretending it is another reconstruction problem. Controlled renders
with reconstruction disabled and with PPG, RCD, AMaZE and Rawler demosaicing all
retain the same magenta/blue source colour; on `_DSC1289`, only 0.7% of the
purple-mask pixels have any reconstruction uncertainty. A spatial
neutralisation experiment produced visible white halos and was rejected.

Highlight desaturation therefore now follows a peak-preserving path to white:
the lower display-linear channels rise continuously toward the brightest one,
while that brightest channel never falls. Previously it only contracted chroma
around rendered luminance, which could darken the peak and leave a coloured
contour beside reconstructed white. The existing headroom calculation remains
the clipping guard, and gamut compression is re-anchored after the white mix.
On the exact pre-change/current-source comparison, `_DSC1289` sky exposure moves
from -0.43 to -0.36 EV and its green deficit from 16.0% to 14.0%; `_DSC1283`
moves from -0.20 to -0.18 EV and 2.7% to 2.46%, while ground exposure changes by
at most 0.01 EV. The contour is reduced rather than erased, consistent with its
measured origin. Across the 58-frame batch the maximum hard-clipped fraction is
unchanged at 0.000284.

### One reconstruction-uncertainty signal, not three approximations of it

`highlight::reconstruct_with_confidence_and_uncertainty` emits a per-pixel
reconstruction-uncertainty map in the *raw* domain — the only place where "was
this channel at the sensor's clip point?" is a measurement rather than a guess.
`tone::render` consumed it for the chroma path. The two local-tone operators did
not: `localtone::build` and `localtone::build_hdr` each re-derived their own
approximation of the same quantity by running the `0.92→0.985` clip ramp over
the *developed* pixel, and `tone.rs` kept a third copy for the vibrance and
highlight-desaturation terms. Three transcriptions of one formula, and the
changelog's own argument for replacing the proxy in the chroma path — that a
reconstructed pixel which tone-maps dim is invisible to a brightness proxy —
applied just as well to the two gates that never got it.

They now share one implementation. `highlight::clip_confidence`,
`synthesis_gate_from_confidence` and `synthesis_gate` own the ramp constants and
the `r * (0.75 + 0.25 * mean_c)` blend; `build`/`build_hdr` take the real map as
a parameter, and the pipeline and library API hand them the same buffer the
renderer already gets. The developed-pixel derivation survives only as an
explicit fallback for callers with no map (`--highlight-reconstruction 0`, the
Rawler colour path, unit tests). A mismatched map length is an error, not an
out-of-bounds read.

This is a behaviour fix, not just a tidy-up: the developed pixel is post-white-
balance, so on an A7C the proxy fired on blue-sky pixels the sensor never
clipped (blue is multiplied ~1.8x) while missing reconstructed pixels the tone
curve lands below the ramp. On the blown-sky cohort at `--hdr 0.5` the
compression that the proxy was wrongly withholding comes back: highlight
compression covers 18.5→19.0% (`_DSC1282`), 16.1→18.3% (`_DSC1283`),
20.9→25.8% (`_DSC1288`), 26.8→29.1% (`_DSC1289`) and 19.0→18.3% (`_DSC1290`) of
the frame, with the EV caps and the shadow-lift fraction unmoved; `--local-tone
0.35` moves the same way (23.0→27.5% on `_DSC1288`). Default output is
unaffected — verified byte-identical field-by-field over `raw/raw_3rd_batch`
(58 frames, ignoring `elapsed_ms`), since neither operator runs unless asked
for. `hdr_gate_follows_the_reconstruction_map_on_dim_pixels` and
`local_tone_gate_follows_the_reconstruction_map_on_dim_pixels` pin the fix on a
fixture that stays entirely below the clip ramp, where only a real map can gate
anything.

### `--hdr`: edge-aware single-frame local tone, off by default

Slice 8 of the white-blowout plan, and the first HDR work: not an HDR *output*
container (`docs/HDR_EVALUATION.md` measured under 1 EV of unclipped headroom on
the blown-sky cohort, so a wider container has nothing to hold) but the
single-frame local tone mapping `docs/white-blowout-advice.md` §"Where HDR
belongs" actually asks for. An edge-aware base/detail split in log2 luminance —
`B = guided_filter(L)`, `D = L - B`, `dEV = B_compressed + kD - L` — compresses
the broad sky-versus-ground range while keeping local contrast, and hands
`tone::render` one scalar EV gain per pixel through the same path as
`--local-tone` (never an independent per-channel curve).

The base is a self-guided (He et al.) filter, so the compression does not bleed a
halo across a hard edge; that is pinned by `hdr_hard_edge_does_not_bleed_a_halo`.
Compression is toward the base median, which keeps the *median* correction at
zero so exposure does not drift — 1.8e-6 EV measured on `_DSC1289.ARW`, and
bounded by `hdr_median_correction_stays_near_zero`. Shadow lift is capped at
`+0.6 EV` and highlight compression at `-0.9 EV` (advice's ranges); lift is
withheld below the frame's noise floor and wherever highlight reconstruction
synthesised colour, reusing the Slice 6 uncertainty gate so HDR never
re-exposes an invented sky.

Measured on the blown-sky frame `_DSC1289.ARW` at `--hdr 0.5`: the low-frequency
base span narrows from 5.80 to 4.35 EV, corrections span -0.45..+0.30 EV, 30.4%
of the frame lifted and 26.8% compressed. It is **not** wired into the automatic
profile: the advice's default-on gate is a halo pass on real leaf/branch/ridge
crops, which needs eyes, so this ships as an opt-in lever only.

`--hdr 0` is byte-identical to omitting it (verified on `raw/raw_3rd_batch`,
58 frames, field-by-field against the pre-change summary, ignoring only
`schema_version` and `elapsed_ms`) and deterministic under `--jobs 8`. `--hdr`
and `--local-tone` are two local-tone operators and the CLI rejects passing
both. `REPORT_SCHEMA_VERSION` 15 → 16, adding the `hdr` sidecar block, which is
omitted entirely when the operator is off.

### Blown skies rendered lavender-magenta: the near-white anchor rule

`52881d2` fixed the *fully* clipped case — a sun glint with all three channels
at the sensor's saturation level had been rendering with the raw white-balance
spread exposed as a colour cast. It did not fix the case that actually dominates
a daylight sky, where **two** channels clip and one survives, and that is what
the tropical batch in `raw/raw_3rd_batch` was still showing: whole skies in
`_DSC1282`, `_DSC1283`, `_DSC1288`, `_DSC1289` and `_DSC1290` came out lavender.

Two clipped channels stopped at the same raw level, so the ratio between them is
not a measurement — it is the white-balance coefficients. `highlight::reconstruct`
anchored only on the lone survivor, and never lowers a channel, so a clipped
channel whose own white-balanced value already exceeded the survivor was left
untouched while the other was lifted only part-way toward it. The coefficient
spread survived intact between them. On an A7C at these frames' as-shot balance
(red 2.219x, blue 1.773x, green 1.0x) that is red and blue high with green
trailing: magenta. The default `--highlight-reconstruction 0.75` made it worse
rather than safer, since a partial blend toward neutral is by construction a
fraction of the cast; at 1.0 the same frames still showed it, because the anchor
itself was wrong.

Fixed by making the clipped-channel *count* select the rule, since that is what
distinguishes a coloured highlight from a near-white one:

* **One channel clipped** — unchanged in every respect. Two exact survivors still
  define a real colour, the anchor is still the brighter of them, and `strength`
  still blends, because lifting the clipped channel toward them is a hue
  assumption. This cohort renders bit-for-bit as it did before.
* **Two or three clipped** (`NEAR_WHITE_CLIPPED_CHANNELS`) — the anchor widens to
  the largest white-balanced value over *all* channels, clipped ones included, so
  every clipped channel lands on one level: as bright as the pixel's brightest
  evidence, as neutral as the evidence allows. Applied at full strength, because
  the determination here is that the pixel is achromatic and a partial blend
  toward achromatic is just a fraction of the artefact. The previous
  fully-clipped fallback is the degenerate case of this rule, so the two special
  cases collapse into one.

Measured on the decoded raws, in the near-white cohort of each frame, as the
green deficit against the brightest channel after white balance and the colour
matrix — the quantity the eye reads as magenta:

| Frame      | Near-white pixels | Before (0.75) | Before (1.0) | After |
|------------|-------------------|---------------|--------------|-------|
| `_DSC1283` |            12.42% |         37.5% |        14.4% |  0.0% |
| `_DSC1288` |             3.44% |         28.5% |         8.4% |  0.0% |
| `_DSC1290` |             2.81% |         78.4% |        73.0% |  0.0% |

The one-clipped cohort is byte-identical across all three columns, which is the
check that the fix is confined to where it belongs. Pinned by
`two_clipped_channels_land_on_one_white_balanced_level`,
`near_white_reconstruction_is_independent_of_strength`,
`one_clipped_channel_keeps_the_survivor_anchor_and_the_strength_blend` and
`reconstruction_never_darkens_a_channel`.

This changes default output on any frame with near-white highlights, which is
deliberate — it is the defect being fixed, not a new feature. Nine of the 58
files in the batch have a near-white fraction above 1%; the median across the
batch is 0.0003%, so most frames do not move at all.
`--highlight-reconstruction 0` remains byte-identical to before, since the
caller still skips the module entirely.

`REPORT_SCHEMA_VERSION` 13 → 14, adding
`color.highlight_reconstruction.near_white_pixels`. It is the number that
predicts the defect without looking at the picture: five of the six worst frames
in the batch by this metric are exactly the five flagged by eye. A large value
also means the sky is unrecoverable — see `docs/HDR_EVALUATION.md`, which
measured under 1 EV of *unclipped* headroom above diffuse white on every one of
these frames and concluded that HDR output would not have helped this defect.
`--summary` prints the near-white total alongside the rebuilt-pixel count.

`check.bat` was a copy from another repository and referenced a `SYSEngine`
workspace and a `cargo-checker.exe` that do not exist here; rewritten for this
crate, release-mode throughout, with a `check.bat sky` mode that renders just
these five frames for eyeball grading.

### `--highlight-contrast`: a sky lever that leaves the ground alone

Grading the fix above against the paired camera JPEGs turned up a second,
separate question. Percentile-matching our output against the camera's on the
same five frames:

| percentile | p10 | p30 | p50 | p70 | p90 | p97 | p99 | p99.9 |
|---|---|---|---|---|---|---|---|---|
| ours − camera, EV | +0.88 | +0.39 | −0.04 | −0.26 | −0.43 | −0.52 | −0.36 | −0.23 |

Not an exposure offset — midtones match to 0.04 EV and the ground band matches
to 0.07 EV on four of the five frames — but a shoulder that rolls off about half
a stop earlier than Sony's. That is why the sky never reaches
`highlight_desaturation` and keeps the saturation that reads as violet on
`_DSC1289`, where 15% of the remaining purple is one-channel-clipped pixels the
reconstruction rule deliberately does not touch.

This is *not* being treated as a defect, because `docs/STATUS.md` already
records it as a decision: "the camera desaturates its shoulder hard and this
program deliberately does not... a fact about two rendering intents, not an
error with a fix." Re-tuning `contrast` against five frames would overturn a
call measured across 258, and it would buy the highlights by darkening shadows
that currently match the camera.

So the change is a knob, not a new default. `--highlight-contrast FACTOR`
multiplies the tone curve's *highlight* exponent alone:

```
highlight_power = clamp(contrast * highlight_contrast * white_input_ev / white_output_ev, 0.45, 4.0)
```

`map_ev` is anchored at middle grey with independent branches, so raising this
lifts everything above grey and provably moves nothing at or below it —
`highlight_contrast_raises_highlights_and_leaves_everything_below_grey_alone`
sweeps both branches and pins exactly that. The default is 1.0 and multiplying
by 1.0 is exact, so the derived exponent is bit-identical to the previous
expression; `the_default_highlight_contrast_is_bit_identical` pins it across
three presets and four exposures. That exactness is load-bearing rather than
tidy: `highlight_power` feeds `tone::inverse_map_ev`, so a one-ulp difference
would move the preview oracle's inverted target and with it the exposure of
every frame carrying a preview. For the same reason the scale is applied inside
`derive_params` rather than patched onto `ToneParams` afterwards the way
`saturation_scale` is — saturation is the one parameter nothing else derives
from, and this is not it.

No schema change: `contrast` and `highlight_power` are already serialized, so
the effect is visible in existing sidecars.

### Grading harness for the sky question

`tools/grade_sky.py` measures finished JPEGs against the camera's own JPEG of
the same capture — sky and ground brightness in EV, and the green-deficit
statistic that *is* the lavender failure rather than a proxy for it. It reads
rendered files rather than reimplementing the pipeline, so it cannot drift out
of sync with it. `check.bat sweep` renders the five affected frames plus three
clean neighbours from the same batch across `--highlight-contrast` 1.00/1.20/
1.40 and `--local-tone` 0.35/0.70 and prints the table. The controls are the
point: a setting that fixes the sky frames by degrading the clean ones is not an
improvement, and without them in the table that is invisible.

On the shipped renders the statistic separates the cohorts cleanly — sky green
deficit 15–41% and 2–13% of the frame reading purple on the five affected
frames, against 0% and ~1% on their neighbours — which is what makes it usable
as a sweep target.

### Batched sRGB encode

Flamegraph profiling (`tools/flamegraph_profile.py`, new) over the full A7C
corpus at `--jobs 1` found `libm`'s `powf`/`log2f`/`exp2f` at ~15% of self time
combined, plus more inside `tone::render_pixel_local` (17.5% self time) and
whatever got inlined into rayon's per-pixel dispatch (~46%). The single
largest, most reducible piece: `render_pixel_local`'s final step called
`srgb_encode` — an exact `powf(1.0/2.4)` — three times per pixel,
unconditionally, for every pixel of every image.

The [`linear-srgb`](https://github.com/imazen/linear-srgb) crate's fast path
is specifically a SIMD *slice* operation — its single-value call measured
*slower* than our own `powf` (65ms vs 26ms over 4M calls), so a drop-in swap
inside the per-pixel loop would have been a regression. `render` now runs in
two passes instead: the existing rayon-parallel per-pixel loop computes
everything through `compress_gamut` into an intermediate linear-RGB buffer
(`render_pixel_linear`, `[f32; 3]`, no encode), then a second pass batch-
encodes the whole buffer to `u16` via `linear_srgb::default::linear_to_srgb_u16_slice`
in rayon-parallel 65536-element chunks, each chunk SIMD-dispatched by the
crate at runtime.

The crate's fast path uses C0-continuous sRGB constants (offset 0.055011,
threshold 0.03929) rather than the IEC textbook constants (0.055, 0.040449936)
`srgb_encode`/`srgb_decode` still use elsewhere (tests, `render_baseline`,
preview linearization) — an exhaustive `[0, 1]` sweep against the exact powf
curve measured max 1 u16-level deviation, mean 0.2; a real-file lossless PNG
diff against the pre-change renderer confirmed exactly that (max 1 level,
0.5% of pixels touched at all, 0% by more than 1 level) — invisible at the
8-bit JPEG output this pipeline defaults to. `icc_curve_matches_render_transfer_function`
(1/2048 tolerance) still passes with ample margin.

Measured on 80 A7C files, `--jobs 1`, real JPEG output, machine otherwise
idle: 72.6s/68.6s before vs 67.2s/68.0s after across two reversed-order runs
(~4-7% wall-clock, ~50-70ms/file) — modest because encode was only a slice of
total per-file time, not the dramatic multiple the crate advertises for the
encode step in isolation. Full 258-file corpus still renders 258/258 with
zero failures.

### Two more per-pixel transcendental calls removed

Re-profiling after the sRGB batching above still showed `libm`'s `log2f`/
`exp2f` at a combined ~7% self time, plus `render_pixel_linear` itself at
15.68%. Two more provably byte-identical cuts, no accuracy tradeoff:

* `exposure_gain = (exposure_ev + local_ev).exp2()` was recomputed every
  pixel. Without a local tone map, `local_ev` is `0.0` for every pixel in the
  image — `render` now hoists the gain to one `exp2()` call per image instead
  of up to ~10M redundant ones; `0.0` addition and the same `exp2()` input are
  exact in IEEE 754, so this is bit-for-bit identical, not just close.
* `input_ev = (norm / MID_GRAY).log2()` recomputed `luminance_ev` from
  scratch whenever `norm == source_luminance`, which is exactly every pixel at
  or below middle gray (`smoothstep` clamps negative input to `0.0`, making
  `highlight_weight` — and therefore the highlight-vs-luminance blend —
  exactly zero): `x * 1.0 + y * 0.0 == x` bit-for-bit for finite `x, y`, so
  reusing `luminance_ev` there is the same value the second `log2` call would
  have produced. `log2f`'s self time roughly halved (4.95% → 2.58%) on the
  next profile.

Measured on 100 A7C files, `--jobs 1`, real JPEG output, against the true
pre-session baseline (before this entry and the one above), two reversed-order
runs: 83.72s/83.26s before vs 80.94s/80.53s after (~3.3% wall-clock, both
orderings agree). Full 258-file corpus: 258/258, zero failures; full test
suite unchanged (251 passed, no assertions needed updating — expected, since
both cuts are exact).

The next-largest remaining piece was diffuse: demosaic, hot-pixel suppression,
chroma reduction and sharpening's per-pixel work mostly showed up as inlined
`rayon::iter::plumbing::bridge_producer_consumer::helper` self time rather
than under its own symbol (`demosaic::interpolate_difference` was the one
exception, ~2.5-2.75% on its own), so attributing it needed more than a
flamegraph read — see the next entry.

### Hot-pixel median sort deferred to the correction path

`rayon`'s monomorphization means every distinct `.par_iter()`-family call site
in the program compiles to its own copy of `bridge_producer_consumer::helper`,
but they all share that one demangled name, so `perf report`'s default
per-symbol view had been merging dozens of unrelated call sites into one
opaque ~46%-of-runtime bucket (the previous entry's "diffuse" piece).
Splitting it back out — matching each merged sample to its actual static
address range via `nm -S` and `perf script -F dsoff` (ASLR-independent),
then reading the disassembly at each address for a recognizable call or
source comment — found one single instantiation at **40.73% of the entire
profile's samples**: `hotpixels::correct_cfa`'s inner loop.

`correct_cfa` runs over every CFA photosite, and for each one gathers its
same-colour neighbours (up to 24, in a 5x5 window) and unconditionally
sorted them to compute a median — a replacement value used only when the
site is actually corrected. On this corpus, corrections are a tiny fraction
of a percent of examined sites (9191 of hundreds of millions across the full
258-file corpus), so the sort was overwhelmingly wasted work: computed for
every site, used by almost none. Moving `sort_unstable_by` + the median
lookup into the two branches that actually push a correction is the same
slice, the same sort, the same median — provably identical output, just
computed lazily. Full corpus: identical `9191 site(s) corrected across 108
frame(s)` before and after; a real-file lossless PNG diff shows zero
additional pixel movement beyond the sRGB-encode entry above (max 1 level,
0.5% of pixels touched — unchanged from that entry's own measurement).

Measured on 100 A7C files, `--jobs 1`, real JPEG output, against the true
pre-session baseline, two reversed-order runs: 83.87s/83.58s before vs
73.37s/73.95s after (**~12% wall-clock** — the single largest win of this
whole optimization pass, more than the other three entries above combined).
Full 258-file corpus: 258/258, zero failures; full test suite unchanged (251
passed).

### Hot-pixel same-colour lookup precomputed per CFA phase

Re-profiling after the sort deferral above still showed `hotpixels::
correct_cfa` at 26.05% of the whole profile — down from 40.73%, but still the
largest single piece, and still the same function. The sort was gone; what's
left is `gather_same_colour` asking `cfa.cfa_color_at` up to 24 times per
photosite (once per candidate in the 5x5 search window) to find which
candidates share the site's own colour.

The CFA pattern repeats every `height x width` sites (2x2 for the A7C's
Bayer sensor), so which window offsets are same-coloured depends only on a
site's *phase* — `(row % height, col % width)` — never on its absolute
position. `SameColourOffsets::new` now computes each phase's offset list
once, before the parallel loop, from the same `cfa.cfa_color_at` calls the
old code made per pixel; `gather_same_colour` looks the list up per site
instead of re-deriving it, dropping the per-candidate colour comparison from
the hot loop entirely — same offsets, same values gathered, same corrections.
Full corpus: identical `9191 site(s) corrected across 108 frame(s)` before
and after.

Measured on 100 A7C files, `--jobs 1`, real JPEG output, three repetitions
each (alternating, fresh output directories) after a machine-load outlier was
caught and discarded: v6 70.37s/70.23s/69.37s vs the true pre-session
baseline 84.86s/89.02s/84.59s — **~19% wall-clock cumulative** across every
entry in this "Batched sRGB encode" section. Full 258-file corpus: 258/258,
zero failures; full test suite unchanged (251 passed).

### Sharpen computes each pixel's luminance once instead of ten times

Re-reading the `bridge_producer_consumer::helper` bucket with the same
address-to-call-site technique as the two entries above — but resolving through
DWARF (`addr2line -i` on the `profiling` binary, which keeps debug info) rather
than disassembly, which names the inlined source function directly — put
`sharpen::apply`'s mask loop at **9.4% of the whole profile** once the
hot-pixel work above was removed: 10.28% of the merged bucket in the closure
plus 6.77% in `sharpen::luma`, and the bucket is 55.27% of all samples.

The cause is the same shape as the hot-pixel sort: work computed per *window
sample* that only depends on the *pixel*. The unsharp mask reads a 3x3 window
per pixel and called `luma` on each sample, so every pixel's luminance was
recomputed once for each neighbour that could see it — nine window reads plus
the centre, ten `luma` calls per pixel where one will do. `apply` now fills an
`f32` luma plane once, in parallel, and the mask sums that. `luma` is pure and
deterministic, so the value read back is the `f32` the repeated call produced,
and the window is still summed left-to-right, top-to-bottom in the same order:
bit-for-bit identical, not merely close. Two smaller exact cuts ride along —
the window's three rows are sliced once per output row instead of re-derived
per pixel (which also drops the per-sample bounds check, no `unsafe`), and the
sample count is computed rather than accumulated as nine `+= 1.0`, exact
because every integer up to 9 is exact in `f32`.

Wall-clock on this box was too noisy to measure honestly — a control run with
`--sharpen 0`, where the new code is dead, "improved" 3% purely from being
second in its pair. The measurement that carries the claim is therefore
**retired instructions** (`perf stat -e instructions:u`, both hybrid PMUs
summed), which is independent of machine load, over 30 A7C files at `--jobs 1`,
two repetitions in each order, differencing each binary's default run against
its own `--sharpen 0` run so the rest of the pipeline cancels:

| | baseline | after |
|---|---|---|
| whole program | 1471.7 / 1469.2 e9 | 1332.2 / 1332.2 e9 (**-9.4%**) |
| sharpen stage alone | 284.1 / 271.9 e9 | 128.4 / 126.1 e9 (**-54%**) |
| `--sharpen 0` control | 1187.5 / 1197.2 e9 | 1203.8 / 1206.1 e9 (unchanged) |

Wall-clock, full 258-file corpus at the default `--jobs auto` — the real batch
path — two repetitions with the order reversed between them, baseline slower in
both: 70.58s/69.90s before vs 66.84s/65.07s after, **~6% wall-clock**. At
`--jobs 1` over 100 files the same change is ~9% less user CPU (357.1s vs
324.9s mean of three alternating repetitions), matching the instruction count,
but only ~3% of wall — at one file at a time a larger share of the wall clock
is stages where the pool is idle.

Output is unchanged: all 258 corpus JPEGs byte-identical to the previous build,
`summary.json` identical field-for-field apart from the output directory in the
paths. Peak RSS is unchanged too (757.0 MiB vs 757.2 MiB on `_DSC1132.ARW`,
1245.8 MiB vs 1245.6 MiB on `_DSC1255.ARW`): the luma plane adds 4 B/px to a
stage that peaks far below `chroma::apply`, which is what
`memory::PEAK_BYTES_PER_PIXEL` is sized on, so the `--jobs auto` budget is not
affected. 251 tests pass unchanged, clippy clean, and three `--jobs 8` runs of
36 files are byte-identical in both images and sidecars.

### Tone curve tabulated per frame: no libm in the render hot loop

The largest remaining reducible cost in the v5 profile after the sharpen entry
above was `tone::render_pixel_linear` itself: 18.75% self time plus ~10.5% in
the libm calls it makes per pixel — a `log2f` for the pixel's EV, a `powf`
inside `map_ev`, and an `exp2f` to come back to linear (and a second `log2f`
on highlight pixels). All three are 1-D functions of a single linear value
once `ToneParams` is fixed, so `render` now builds a `ToneLut` once per frame
— 3,329 entries covering 2^-38..2^14, 64 samples per octave, ~40 KiB — and
the hot loop replaces the whole transcendental chain with two interpolated
table lookups: source luminance → highlight-blend weight, post-blend norm →
(mapped norm, normalized highlight position). Indexing needs no logarithm
either: for positive floats the IEEE 754 bit pattern is monotonic and
piecewise linear within an octave, so the table is addressed straight from
`to_bits()` and the mantissa-bit fraction *is* the linear interpolation
weight. `map_ev` clamps to a constant outside `[black_input_ev,
white_input_ev]`, which the tabulated range covers by >8 EV on each side, so
range clamping is exact rather than an approximation.

**This is the first perf change that is not bit-identical**, accepted
deliberately: the project has no frozen reference rendering yet, and the
approximation error is bounded far below visibility. Measured against the
previous build on five diverse frames (A7C low/high ISO, extremely bright,
Samsung linear DNG) as 8-bit TIFF: 0.03–0.04% of channel samples differ at
all, essentially all by exactly one 8-bit step (quantization-boundary flips);
the noisiest high-ISO frame has 76 samples out of 72M at 3 steps where a
threshold decision (chroma cap, gamut branch, sharpen shrinkage) flipped on a
~1e-4-relative input change. `lut_matches_the_exact_curve` pins the table to
one part in 10^4 of the exact transcendental curve (absolute 1e-6 linear deep
in the shadows), swept at 16 probes per table segment. The blend weight below
middle grey is *exactly* zero (interpolating between exact-zero entries), so
shadows and midtones still use the pure luminance norm.

The full-corpus `--dry-run --summary` survey is **byte-equivalent across all
46,386 fields**: analysis, classification, and every chosen parameter are
untouched — only rendered pixel values move, and only at the last bit.

Retired instructions (`perf stat -e instructions:u`, both hybrid PMUs summed,
12 A7C files, `--jobs 1`, two repetitions in each order): 497.5/499.4 e9
before vs 459.5/451.6 e9 after, **-8.6% whole-program**. Wall-clock over the
full 258-file corpus at `--jobs auto`, order reversed between repetitions,
under heavy background load: 153.3s/158.1s vs 147.1s/144.5s, ~6% — consistent
with the instruction count. 253 tests pass (two new), clippy clean, and three
`--jobs 8` runs are byte-identical in images and sidecars.

### One automatic archive profile

The bare executable now asks only for input paths and an output directory. It no
longer presents a decision for every processing stage. Interactive and ordinary
flag-based runs both start from the versioned `archive-auto-v2` profile:
recursive discovery, memory-sized concurrency, owned colour, automatic tone,
noise-aware chroma reduction and sharpening, metadata, and an automatic batch
summary.

The default output is an archive-oriented JPEG: quality 95, 4:4:4 chroma,
baseline coding and optimized Huffman tables. Per-image JSON sidecars are
opt-in (`--sidecar`); one `summary.json` per batch is the default. Expert flags
remain available for controlled comparisons.

### Adaptive Bayer demosaic and sensor-domain cleanup

Ordinary Bayer files now use an owned, deterministic edge-directed demosaic.
`--demosaic auto` keeps mature PPG on noisy or textured mosaics and selects an
owned RCD or AMaZE-class path only when measured noise and green-phase agreement
pass strict gates. A real dense-branch frame is the regression behind that
conservative fallback. All three methods remain directly selectable; the
selected method, selector version and measurements are recorded per frame.

Hot/dead pixels are suppressed on the CFA mosaic before interpolation, and
partially clipped RGB highlights are reconstructed from surviving channels
before white balance and colour conversion. Both operators are deterministic,
have explicit zero-strength byte-identity paths and report their activity.

Fully-clipped highlights — every raw channel at the sensor's clip point, as in
a sun glint on water or a lens-flare core — fell through the reconstruction
above uncorrected, because it only had an anchor to lift toward when at least
one channel survived. The white-balance spread (A7C red ~2.3x, blue ~1.6x
against green's 1.0x) then showed straight through as a magenta cast on an A7C
corpus frame (`raw/arw/_DSC0924.ARW`), 4.25% of the sparkle region's pixels
past a strong-magenta threshold. `highlight::reconstruct` now falls back to
anchoring on the clipped channel with the largest white-balance coefficient
when none survive, cutting that fraction to 0.32% on the same frame and region.

### DNG 1.7 matrix colour is automatic

The default owned path composes either DNG camera-to-XYZ route: `ForwardMatrix`,
or `ColorMatrix` with Bradford adaptation and optional `ReductionMatrix`.
`AnalogBalance`, signature-gated `CameraCalibration`, `AsShotNeutral`,
`AsShotWhiteXY`, one/two/three calibration sets, custom xy or spectral
`IlluminantData`, and three- or four-channel camera profiles are supported.
Malformed or incomplete profiles safely fall back to the decoder camera matrix;
`--no-dng-color` provides a diagnostic control.

The implementation reads numbered tags directly rather than recovering them
from Rawler's illuminant-keyed map, iterates the complete
`AnalogBalance × CameraCalibration × ColorMatrix` white-point transform, uses
inverse-temperature interpolation for two illuminants and deterministic
chromaticity weights for three, and reports every matrix branch used. Synthetic
matrix/white-point invariants and the local ProShot dual-illuminant profile
cover the path.

### Standardized DNG lens correction

The owned path now parses DNG `OpcodeList3` and applies `WarpRectilinear` and
`FixVignetteRadial` immediately after demosaic and before `DefaultCrop`.
Radial/tangential distortion, per-channel lateral chromatic aberration, and
radial vignetting are supported without a camera-model table. Unknown or
malformed required operations disable the list; absent metadata is a strict
no-op. The local ProShot phone DNG exercises a real embedded warp.
`--no-lens-correction` provides the compatibility control. This image-affecting
default advances the unattended profile to `archive-auto-v2`.

### In-memory embedding API

`api::render_file` runs the automatic pipeline without writing a file and
returns a `RenderedImage`: dimensions, stride, explicit pixel format, packed
bytes, and the full render report. `Rgb8Srgb` and network-order
`Rgb16SrgbBe` are available. `RenderOptions::automatic` shares the command-line
image defaults, while `RenderOptions::from_run_options` lets an embedding reuse
a batch configuration. `examples/in-memory.rs` is the minimal handoff example.

### JPEG output moved to the `jpeg-encoder` crate

JPEG encoding now goes through `jpeg-encoder` rather than `image`'s encoder, and
its knobs are exposed on the flag CLI:

* `--jpeg-subsampling <auto|444|422|420>`
* `--jpeg-progressive`
* `--no-jpeg-optimize` (disable the automatic optimized Huffman pass)

`--jpeg-quality` is unchanged, and the source EXIF (`APP1`) and sRGB ICC profile
(`APP2`) are still embedded. The no-metadata JPEG path remains byte-identical to
itself with and without metadata attached, so the regression gate is intact.

## 0.1.19 — the batch sizes itself

### `--jobs` defaults to `auto`

`src/memory.rs` decides how many files to hold in flight from the memory the
operating system reports free and the size of the largest input, and the run
header says what it decided on:

```text
raw-autotune v0.1.19 | 376 file(s) | preset=auto | concurrent images=5 \
  (auto: 22.76 GiB available, 2.67 GiB per image at 49.9 MP)
```

This closes `docs/PLAN.md` criterion 5, which was down to this one gap: a tool
for unattended archiving cannot ship documentation reading "keep `--jobs` at 3 or
below when the batch contains 50-megapixel files" and "`--jobs 8` over the full
corpus is killed by the OOM killer on a 31 GiB machine". That is a per-source
flag wearing a different name, and the program has every number it needs to
work it out itself.

**What one image costs.** Peak resident set per file, measured with
`/usr/bin/time -v` at 0.1.18 with every optional operator forced on
(`--chroma-denoise 2 --local-tone 1`):

| frame | pixels | peak RSS | bytes/pixel |
|---|---|---|---|
| `_DSC0883.ARW` | 10.5 MP | 417 MiB | 41.6 |
| `20260729_114901.dng` | 12.5 MP | 479 MiB | 40.2 |
| `_DSC1236.ARW` | 24.3 MP | 913 MiB | 39.3 |
| `_DSC1250.ARW` (ISO 12800) | 24.3 MP | 1216 MiB | **52.4** |
| `20260728_114800.dng` | 49.9 MP | 1882 MiB | 39.5 |

The spread is the interesting part, and it is not resolution. `20260728_114335`
and `20260728_114339` are the same camera, the same dimensions and the same
20,137,212 bytes on disk, and they peak at 215 MiB and 426 MiB respectively,
reproducibly. The difference is `chroma::apply`, which allocates a
full-resolution `chroma` (12 B/px), `luma` (4 B/px) and `scratch` (12 B/px) plus
the guided stage's own planes — and which runs only on frames noisy enough to
need it, which is a property of the picture and cannot be known before the file
is decoded. So the budget assumes the noisy path on every frame. `--local-tone`
turns out to need no separate allowance: on the same frame it peaks at
38.4 B/px against chroma's 52.4, so covering chroma covers it.

The constant is 56 B/px against a measured worst case of 52.4, plus 64 MiB of
per-file overhead against a fitted 26 MiB. Both are rounded away from the
measurement on purpose: overestimating costs one worker, underestimating kills a
batch two hours in.

**How the size of each input is known before it is opened.** `memory::raw_pixels`
reads the TIFF directory and takes the largest IFD declaring a CFA or LinearRaw
photometric interpretation — no pixel data, no decode, well under a second for
the whole corpus. `tests/probe_dimensions.rs` checks it against what the decoder
finds on every RAW under `raw/`: **376 of 376, worst overshoot 1.0000x**. The
test asserts the two bounds that matter rather than equality — the probe may
never come in under the decoded frame, and may not overshoot it by more than
10% — because the directory declares the stored frame and a source with a wider
border would legitimately overshoot. A file whose directory cannot be read falls
back to its size on disk at an assumed 1 pixel per byte, roughly twice the
corpus's real 2.0 bytes per pixel, which is the safe direction.

**What it chooses.** The batch is sized on the *largest* input, because workers
pull from a shared queue and the five biggest files can be in flight together.
70% of available memory is the budget; the rest absorbs `MemAvailable` being an
estimate that moves, the batch's own output and page cache, and the assumption
that concurrent workers peak simultaneously. The processor count is a hard
ceiling — per-image stages already use every core. On this 31 GiB machine with
22.8 GiB free, the full 376-file corpus plans 5 workers.

The budget is deliberately looser than what a run actually uses: those 5 workers
are budgeted 13.3 GiB, and rendering all 376 files to JPEG peaked at **5.80 GiB**
in 2 min 32 s. Both gaps are the point — the 50-megapixel frames sized the budget
but are 13 of 376 and rarely in flight together, and the frames that need the
chroma stage are a different subset again. Sizing for the case where they
coincide is what makes the run survivable unattended, which is the criterion this
closes.

Memory is read from `MemAvailable` on Linux and `GlobalMemoryStatusEx` on
Windows (declared inline; `windows-sys` would be a dependency tree for one
struct and one function). A platform that answers neither gets one worker, which
is what this program did for its whole life until now.

`--jobs N` still means exactly N. Nothing here changes what is rendered: the
whole-corpus `--dry-run --summary` over 376 files is identical field-for-field
to a 0.1.18 baseline with `elapsed_ms` ignored, and 24 JPEGs spanning all four
sources are byte-identical between `--jobs 1` and `--jobs auto`.

## 0.1.18 — the scorecard learns to see colour, and the regression is fixed

### Relicensed MIT → AGPL-3.0-or-later

Deliberate, and it removes a constraint rather than adding one. This program lives
among GPL-family RAW tooling, and being permissively licensed meant the best
available implementations of things it needs were legally off limits while being
technically ideal. `docs/REVIEW-2026-07-30.md` rejected RCD/AMaZE demosaic on
exactly those grounds — "porting is a licence decision, not an engineering one".
That objection is now void: RawTherapee's and darktable's GPL-3 algorithms are
usable, and the demosaic question returns to the engineering queue on its merits
(where it is still not the current bottleneck, so it stays deferred). The zenraw
verdict is likewise no longer licence-blocked, though it never rested on the licence
and does not change.

`LICENSE` now carries the verbatim AGPL-3.0 text; `LICENSE-MIT` is removed;
`Cargo.toml` declares `AGPL-3.0-or-later`. Rawler stays LGPL-2.1 and linking it from
a copyleft program is precisely what the LGPL exists to permit, so nothing about the
dependency changes. Versions already distributed remain available under MIT to
whoever received them — that is not retractable and is not being retracted.

Worth knowing rather than discovering: AGPL §13 obliges offering source to users who
interact with the program over a network. This is a local batch CLI, so it never
fires, and the licence behaves as GPL-3 here. It would begin to matter only if this
were put behind a service.

0.1.17 ended on a deliberate negative: the owned colour path lost on
`crushed_fraction`, so `rawler` stayed the default. Two things were wrong, and
they turned out to be the same shape of mistake — the program could not see what
it was doing. One was a real defect in the tone curve. The other was that the
scorecard had no axis capable of rewarding the owned path even when it was right.

Both are now fixed, and the owned path wins on the axis that matters.

### The scorecard can now see hue

The four standing axes are highlights kept, shadows kept, tonal detail and local
detail. None of them can see a *hue* shift — and keeping an out-of-gamut colour's
hue instead of letting a clip rotate it is the entire purpose of the owned colour
path. Worse, `crushed_fraction` was **structurally unable** to favour it:
post-`Calibrate` data has no negatives, so rawler could never crush by that route
while the owned path could only add zeros. That row was decided before a single
frame was rendered.

- **`src/oklab.rs`** — linear sRGB to Oklab, hue as `atan2(b, a)`. Oklab rather
  than CIELAB because CIELAB's hue angle bends for saturated blues, which is
  exactly the out-of-gamut population here: skies, and the blue channel an A7C's
  white point multiplies by about 1.6. The cube root is signed and nothing is
  clamped — clamping would destroy the negatives the module exists to measure.
- **A per-pixel hue comparison on a canonical grid** (`src/reference.rs`).
  Everything in that module was aggregate-only before, and a frame's *mean* hue is
  dominated by whatever colour covers most of it, so aggregates cannot see this.
  The reference's decoded pixels are freed before our render exists — deliberately,
  so a 150 MB phone JPEG and the developer's peak never coexist — so a 512-px-long-
  edge linear-light thumbnail is retained instead, about 2 MB. Our render is
  box-averaged **onto that same grid**, and the comparison refuses to run when the
  two renderings are different crops. That also delivers the review's
  "canonically resize and align paired outputs" item.
- **`measured.mean_saturation_highlight`** — saturation restricted to pixels above
  0.7 luminance, added because the whole-frame figure cannot answer the question
  the review asked about the 1.20 saturation multiplier.

One bug worth recording, because it was invisible until the numbers looked wrong:
the first version derived each image's canonical grid independently, and 35 of 106
pairs were then declined as "different crops" when their aspect ratios agreed to
0.13% — two shapes that round to grids a pixel apart. Resampling the second image
*onto* the first's grid fixed it; all 106 pairs now compare. A rounding artifact
had been wearing a geometry mismatch's costume, and it would have quietly halved
the corpus this axis could reach.

### The `crushed_fraction` regression: found, fixed, verified against a prediction

`analyze::luminance` is a **signed** weighted sum, so a pixel with a large enough
negative channel has negative luminance. `tone::render_pixel_local` clamped its
chroma anchor with `luminance(rgb).clamp(0.0, 1.0)`, so such a pixel anchored at
exactly 0 — and `compress_gamut`'s scale is `anchor / (anchor - min)`, which is
then `0 / |min|` = 0, multiplying **every** channel by zero. The pixel collapsed to
pure black *including its positive channels*, while rawler's per-channel clip keeps
those. On that cohort the owned path was strictly **more** destructive than the clip
it replaced, which is the opposite of what removing a clip is supposed to do.

The fix is one clamp: the anchor is floored at `black_output_linear`, which is what
`mapped_norm` three lines above was already clamped to. The curve and the chroma
anchor had simply disagreed about where black is.

**Measured against the prediction 0.1.17 recorded**, on 108 paired frames, owned
against rawler head to head:

```text
axis                     before A1              after A1
crushed_fraction     0 better,  87 same, 21 worse   0 better, 108 same,  0 worse
luminance_entropy   36 better,   5 same, 67 worse  41 better,   5 same, 62 worse
average_gradient    84 better,   0 same, 24 worse  84 better,   0 same, 24 worse
near_white_fraction 34 better,  35 same, 39 worse  34 better,  35 same, 39 worse
```

The regression is gone entirely, and the local-detail win is untouched.

This moves default-path output, which the byte-identity rule does not cover — it is
a bug fix in shared code, with precedent in 0.1.16. The movement is small and
confined to deep shadows, as the mechanism predicts: **16 of 108 frames** change at
all, with median deltas of -0.00013 on `crushed_fraction`, -0.0016 bits of entropy
and +0.001 of mean level. Determinism holds; images are byte-identical at
`--jobs 8` against `--jobs 1`.

### The owned path wins on hue

With the axis in place and the regression fixed, on 106 pairs:

| | rawler | owned |
|---|---:|---:|
| hue vs camera, median | 12.09° | **11.27°** |
| hue vs camera, mean | 21.04° | **20.61°** |
| highlight saturation ratio | 1.528 | 1.619 |

Read the *mean*, not the median, and read the restricted cohort rather than the
whole corpus. The clip only touches out-of-gamut pixels, a minority of most frames,
so a large improvement there barely moves a corpus median — and indeed the median
change across all frames is 0.0000° while the best frame improves by 26.2° and the
worst worsens by 0.14°. **Restricted to the 30 most out-of-gamut frames — the
population the clip actually acts on — the median mean-hue improvement is -0.905°
with only 13 of 30 worse**, and the six largest improvements are all frames where
rawler's clip would have rewritten 33% to 66% of pixels. That is the owned path
doing precisely the job it was built for, finally visible.

`HueComparison` reports mean alongside median for this reason, with the asymmetry
recorded in its doc comment so the next reader does not summarise it with the
wrong statistic.

### A2 and A3 were declined on evidence, not skipped

The plan queued two further pieces. Both were measured for a target first and
neither has one; that is recorded here rather than left as silent scope loss.

- **A noise-versus-colour split for negatives.** The idea was that a negative
  smaller than the sensor noise at that level is noise, and clipping is right for
  it. After the anchor fix there is nothing to fix: `crushed_fraction` is
  0/108/0, and the residual entropy difference is **uncorrelated with negatives**
  (r = -0.16 against `negative_luminance_fraction`, -0.01 against
  `negative_fraction`) while being mildly *positively* correlated with
  `above_one_fraction` (r = +0.16). Half the worst remaining entropy losses have
  zero negative-luminance pixels, and the corpus median residual is -0.000004 bits.
- **A scene-linear gamut operator.** Its precondition was "only if the hue axis
  says `compress_gamut` is still hue-shifting". The axis says the opposite — see
  above. Also worth writing down: the operator as originally proposed was
  *impossible*. "Desaturate toward the achromatic axis preserving hue **and
  luminance**" cannot work for a luminance ≤ 0 pixel, because every non-negative
  RGB triple has non-negative luminance, so the only legal destination is black.
  Stated that way the fix would have reproduced the bug one stage earlier.

### Owning the rescale step — `src/rescale.rs`

The last place Rawler destroyed data before we saw it. `apply_scaling` →
`correct_blacklevel*` clips sub-black samples to zero, which rectifies the sensor
noise floor: a genuinely black region develops to a small *positive* value and true
black is unreachable. That step, plus the demosaic ROI and the default crop, is now
ours. Rawler's `PPGDemosaic` is the only piece still rented — it is not the quality
bottleneck, and it is called directly rather than through the bundled step list.

`--sub-black` is a hidden three-way control rather than a boolean, because one flag
would have conflated two variables:

- `rawler-compat` reproduces `RawImage::apply_scaling` **bit for bit**, defects
  included. The default, so owning the step moved no output at all.
- `clip` fixes the defects but still clips sub-black.
- `preserve` keeps sub-black negative.

Bit-identity was demanded rather than approximated, and proved two independent
ways: eight unit tests clone the `RawImage`, call rawler's own `apply_scaling()` and
compare `f32::to_bits()` element-wise so `+0.0` cannot pass for `-0.0`; and over the
corpus, 376 of 376 files produce identical `analysis` and `parameters` blocks with
six rendered TIFFs byte-identical to the pre-change binary. Two ordering details are
load-bearing and commented as such: compute `white - black` once and then *divide*
(a reciprocal-multiply differs in the last bit), and test the sign with
`is_sign_negative()` rather than `< 0.0`.

**Four latent defects closed, none of which any real file trips.** Said plainly
because the alternative is an unfalsifiable claim: rawler hardcodes a 2×2
black-level repeat and ignores `BlackLevel::{width,height,cpp}`; it does not anchor
the black-level pattern at `ActiveArea` even though it anchors the CFA there;
`as_bayer_array()` silently broadcasts element `[0]` unless the stored length is
exactly 4; and its `chunks_exact_mut(2)` pairing leaves the **last row unnormalized
when height is odd, and the last column when width is odd**, letting raw DN through
into develop. Over 376 files, **zero** trip any of them — every file records equal
levels on a 2×2 or 1×1 repeat, even dimensions, and an `ActiveArea` origin of
`(0,0)`. `RescaleReport::notes` fires if a future file ever does, so the claim
degrades loudly instead of silently.

That also closes the four open questions the plan could not answer statically. The
A7C's black levels come from Rawler's camera config as four *equal* values (512, or
1024 at higher ISO), its white level count is 1 (15360), its `ActiveArea` origin is
`(0,0)`, and it is 6048×4024 — both even, as is every ARW in the corpus.

**And it is cheaper.** Peak working set, `--jobs 1`, with a real render:

| | before | after |
|---|---:|---:|
| 24.3 MP ARW | 321 MB | **242 MB** (−25%) |
| 24.5 MP ×3 LinearRaw | 722 MB | **640 MB** (−11%) |
| `--raw-color-path rawler` (control) | 1002 MB | 1002 MB |

Rawler's `develop_intermediate` clones the whole `RawImage`, converts it to float
and then builds a second full buffer; writing straight into the output from a
borrowed `&RawImage` skips both. Smaller than the ~600 MB the plan estimated, and
the reason is worth recording: that figure modelled *allocation totals* on a 50 MP
file, while this measures working set, which does not track untouched pages or
allocator retention. Direction and attribution are solid; the plan's number was
optimistic. This bears on the `--jobs 8` OOM `docs/STATUS.md` has carried since
before 0.1.12.

One planning claim was **wrong and is corrected here rather than repeated**: the
plan asserted "all 23 Samsung files must be byte-identical across all three modes".
That invariant belongs to the *`LinearRaw`* files only — the 16 Galaxy S24+ frames,
whose `BlackLevel` is 0, so sub-black is unrepresentable and the clip is a strict
no-op. The other Samsung frames are ProShot CFA captures with a black level of
256.25; they do have sub-black samples and they do move under `preserve`. The sharp
check is "the 16 linear DNGs are invariant", and that holds.

Two smaller findings, both pinned by tests rather than claimed as fixes: `bail!` on
a non-positive `white - black` is a behaviour change for a file Rawler would have
"rendered" as `inf`/`NaN` (no corpus file is affected, so nothing moved); and the
widened no-op-crop guard turns out to be *unreachable* given the bounds check, so
Rawler's narrower test is not a live bug — it was backstopped by an assertion that
would have aborted the batch.

### The default is now `--raw-color-path owned`

`docs/REVIEW-2026-07-30.md` set the gate: "rawler stays the default until the owned
path beats it on the scorecard." It now does, so it does not.

Over 106 pairs, head to head against `rawler` on the same files:

```text
average_gradient     84 better,   0 same,  24 worse
crushed_fraction      0 better, 108 same,   0 worse
near_white_fraction  34 better,  35 same,  39 worse
luminance_entropy    41 better,   5 same,  62 worse
hue vs camera        mean 0.69 deg closer; 0.90 deg closer over the
                     30 most out-of-gamut frames, best frame 14 deg
```

The entropy row is the only loss and it is negligible in magnitude: a median of
**-0.0000039 bits** against a scale of about 7.5, with the worst single frame at
-0.081. `luminance_entropy`'s maximiser is histogram equalisation, which this
project has now recorded twice as making it invalid as a one-directional axis. Set
against a large local-detail win, a tie on shadows and a measured hue improvement on
exactly the cohort the change targets, that is not a reason to keep a
data-destroying default.

**`--working-space` stays `srgb`.** BT.2020 was measured and is not clearly better:
it wins `near_white` handsomely (59 better, 43 worse) but gives back local detail
(65/43 against srgb's 81/27) for no additional hue benefit (mean -2.4377° against
-2.4305°). It also cuts out-of-range pixels from a median 0.179% to 0.056%, which is
real but does not show up as image quality here. Available, not default.

### `--sub-black preserve` is the default too — decided by looking, against the metrics

This one the scorecard got wrong, and it is the most useful thing in the release.

`preserve` was measured first and the numbers were discouraging. It more than
doubles the hue win — a median **2.42°** closer to the camera over the 30 most
out-of-gamut frames, against 0.90° for the clipped path — but `crushed_fraction`
gets *worse* on 18 of 108 frames (0 better, 18 worse), `mean_level` falls by up to
**14**, worst-case entropy by 0.42 bits and gradient by 2.24. On that evidence it
was held behind the flag as "probably correct but visible and unlooked-at".

Then somebody looked, which is what `docs/PLAN.md` means by *read the number, then
open the pair*.

**Clipping sub-black puts a magenta cast in the shadows.** The mechanism is
straightforward once seen: rectifying the noise floor lifts each channel's mean
above true black, and white balance then multiplies that pedestal unequally — on an
A7C, red by about 2.3 and blue by 1.6 against green at 1.0. The residue is magenta.
On `_DSC1253`, a night frame with 28.5% sub-black samples, the entire lower half of
the image is visibly tinted and the darkest crop is a solid field of magenta
speckle. Under `preserve` the noise stays symmetric about zero, averages neutral,
and the cast is simply gone. On `_DSC1277`, an ISO 8000 waterfall, the same effect
shows as a red-brown haze over dark foliage that `preserve` removes, leaving the
foliage green. On `_DSC1276` — same scene, ISO 2500, half the sub-black population
— the two renderings are near-identical, so the effect scales with the cause and
does no harm where there is nothing to fix.

Structure survives in every case: rock texture and leaf detail are unchanged. What
turns black is noise that carried no detail and previously turned into coloured
haze instead. So the three metrics that argued against this were describing the fix,
not a defect — which is precisely the failure mode
`docs/PLAN.md` warns about for `average_gradient`, whose maximiser is amplified
noise.

A magenta cast across the shadows of a night frame is the kind of thing criterion 3
means by *ruined*. It has been there the whole life of the project, inherited from
Rawler's `Rescale`, and no metric on the scorecard could see it.

### `crushed_fraction` and `clipped_fraction` were measured at the wrong precision

Found while chasing the above. Our own render is measured in 16 bits by
`OutputStats::measure` while the camera's JPEG is measured in 8 by `measure_rgb8`,
and the two tests were `channel == 0` and `channel == u16::MAX` respectively — so
our side had to hit exactly 0/65535 where the camera's had to hit 0/255. A pixel at
40/65535 is black in every file this program writes and was counted as not crushed.
Both now use display precision: `<= 128` and `>= 65407`, which are exactly the
values `output.rs`'s `(v + 128) / 257` maps to 0 and 255.

**Being precise about what that changed, because it is less than it sounds:** on
the 106-pair corpus, nothing. `clipped_fraction` stays at 94 wins / 10 ties / 2
losses and `crushed_fraction` at 40/66/0, with identical medians — real renderings
put very few pixels in the affected bands, so the thresholds agree in practice and
no previous conclusion moves. Where it bites is where those bands get populated
deliberately: `preserve`'s shadow cost shows as 18 frames worse under the corrected
threshold against 1 frame at +0.000004 under the old one. The cost was real and the
old metric could not see it.

The existing `the_eight_and_sixteen_bit_paths_agree` test asserted agreement on five
statistics and omitted exactly these two, so it could never have caught this. There
is now a second test that covers them.

### The 1.20 saturation multiplier, finally measured where it lives

`docs/REVIEW-2026-07-30.md` suspected the `auto` preset's 1.20 multiplier of
compensating for Rawler's highlight desaturation, and 0.1.17's whole-frame ratio
appeared to exonerate it (1.046 → 1.050). The new highlight-band figure says the
whole-frame number was simply blind: **our highlights sit at 1.53 (rawler) to 1.62
(owned) times the camera's saturation**, against a whole-frame 1.05.

That is a large, previously unmeasured divergence, and it does **not** support the
review's suspicion — it points the other way. We are not under-saturated in
highlights by comparison with the camera; we are half again over. Whether that is
better or worse is taste, not information: the camera desaturates its shoulder
hard, and this program's whole thesis is keeping what the camera throws away. It
needs eyes on a contact sheet, not another constant. Recorded, not acted on, under
the standing heuristic freeze.

### Verification

- **`--sub-black rawler-compat` is bit-identical to Rawler's `apply_scaling`**, by
  eight `f32::to_bits()` unit tests and by 376 of 376 corpus files producing
  identical `analysis` and `parameters` blocks with byte-identical rendered TIFFs.
  Owning the rescale step, on its own, moved nothing.
- **Phase B moved nothing**: a full 376-file survey diffed field by field against
  the 0.1.17 binary shows **zero** behavioural differences; the new statistics are
  additive.
- **A1 and the default flip do move output, deliberately.** A1 changes 16 of 108
  frames, all in deep shadows at ~1e-3 magnitudes. The default flip is the
  scorecard above.
- **376 of 376 files develop with zero failures** on the new default, with zero
  `rescale.notes` raised anywhere.
- **Determinism**: `--jobs 8` against `--jobs 1` gives byte-identical images and
  sidecars.
- 207 tests (19 new in `rescale`, 9 in `oklab`, plus new `metrics`, `reference`,
  `color` and `tone` cases), clippy clean, `cargo fmt --check` clean.

## 0.1.17 — the correctness boundary

An external source-level review recommended stopping heuristic work for a cycle
and fixing the pipeline's correctness boundary instead. Its checkable claims were
verified against this codebase and against rawler 0.7.2's actual source before
anything was adopted; `docs/REVIEW-2026-07-30.md` records what held, what was
overstated, and what was rejected. This release is that boundary.

The headline is a negative result, and it is the useful kind: **the owned colour
path does not yet beat rawler's on the scorecard, so `rawler` stays the default**
— which is exactly the gate the review specified. What the A/B bought is a
diagnosis precise enough to name the next piece of work.

### Own the colour path — `--raw-color-path {rawler|owned}`

Rawler's `ProcessingStep::Calibrate` ends in `clip_euclidean_norm_avg`, which
clips negative channels to zero unconditionally and, for any pixel with a channel
above 1.0, replaces the pixel with the average of its max-normalized colour and
its Euclidean norm. Everything this program measures and renders happened
downstream of that.

`src/color.rs` stops rawler after `Rescale`/`Demosaic`/`CropActiveArea`/
`CropDefault` — camera RGB out — then applies as-shot white balance and a
camera→working-space matrix here, with nothing discarded. The matrix is composed
the way rawler composes its own (row-normalize `xyz_to_cam * working_to_xyz`,
then pseudo-inverse), so at `--working-space srgb` the owned path is rawler's
result *minus the clipping* and the A/B isolates one variable. A test checks the
composition against rawler's own public `normalize`/`multiply`/`pseudo_inverse`
rather than against a transcription of them.

Two things learned writing it, both now pinned by tests:

- **`clip_euclidean_norm_avg` is not a clip.** It does not bound its output:
  `[2.3, 1.0, 1.6]` — an ordinary A7C white point on a blown pixel — comes out as
  `[1.359, 1.076, 1.207]`, still above the white point. What it destroys is the
  *ratio* between channels; the spread collapses from 1.30 to 0.28. The magnitude
  mostly survives and the colour is what is spent. The first version of the test
  asserted an upper bound of 1.0 and failed, which is how this was found.
- **Rawler's illuminant fallback is not deterministic.** `Calibrate` does
  `find(D65).or_else(|| color_matrix.iter().next())`, and that walks a `HashMap`
  — so a file carrying several calibration matrices and no D65 one develops
  differently from one process to the next. Determinism is a product property
  here, so the owned path sorts explicitly (prefer D65, else lowest illuminant
  code) and the summary now counts affected files and warns. **Zero of the 376
  corpus files are affected** — every one carries a D65 matrix — so this is a
  latent hazard, not a live bug, but it is the same `HashMap`-ordering trap
  `CLAUDE.md` already records for IFD lookups.

`--working-space {srgb|rec2020}` rides along, since the composition is mine now.
BT.2020 needs a working→display conversion in `tone.rs`, applied at the top of
the render so every stage below is the code it already was; `WorkingSpace::Srgb`
returns `None` rather than an identity matrix precisely so the default path does
no extra arithmetic at all.

### What the clipping was actually costing

`--raw-color-path owned` reports, per frame, how far rawler's operator would have
moved each pixel — so one run answers the question without a paired before-and-after.

Over 376 files: a median **0.215%** of pixels rewritten, p90 10.0%, **max 66.2%**.
Heavily skewed — 38 frames above 10%, 18 above 25%. So "a large share of
highlights" is true of a minority of frames, and badly true of those.

**The dominant cause is negatives, not highlights**, which the review had it the
other way round: median `negative_fraction` 0.028% against `above_one_fraction`
0.009%, and on the worst frame 61.1% negative against 5.5% above 1.0. The bigger
loss by pixel count was out-of-gamut *colour* clipped to zero, not blown
highlights.

### The scorecard, 106 pairs

Win/tie/lose against the camera JPEG (lower better for the first two, higher for
the last two):

```text
axis                  rawler/srgb      owned/srgb    owned/rec2020
near_white_fraction   48W  1T 57L     48W  1T 57L     49W  1T 56L
crushed_fraction      37W 65T  4L     25W 64T 17L     25W 64T 17L
luminance_entropy     62W  0T 44L     59W  0T 47L     59W  0T 47L
average_gradient      61W  0T 45L     61W  0T 45L     61W  0T 45L
```

Head to head against rawler on the same 108 files: `average_gradient` **84
better, 24 worse** — a real local-detail win, recovered highlight and colour
structure. `crushed_fraction` **0 better, 87 same, 21 worse** and
`luminance_entropy` 36 better, 67 worse — which turn out to be **one regression
reported twice**, with one cause.

#### The regression: negative *luminance*, not negative channels

The first version of this entry blamed "negatives reaching `compress_gamut`" and
was wrong about the mechanism in a way that mattered — it would have led to a fix
that reproduced the bug. An adversarial review of the analysis caught it. The real
mechanism, traced through `tone::render_pixel_local`:

`luminance` is a *signed* weighted sum, so a pixel with a large enough negative
channel has negative luminance. Line 211 sets the chroma anchor with
`luminance(rgb).clamp(0.0, 1.0)` — so that pixel anchors at **0**. Then
`compress_gamut`'s scale is `anchor / (anchor - min)` = `0 / |min|` = **0**, and
every channel is multiplied by it. The pixel collapses to pure black *including
its positive channels*.

That is **strictly more destructive than rawler's clip**, which zeroes only the
offending channel and leaves a dark saturated colour behind. So removing a clip
made these frames worse, not merely differently scored. `src/color.rs` has a test
rendering both versions of one such pixel to pin it.

A negative channel on its own is harmless: `compress_gamut` anchors on a positive
luminance and lands the offending channel on exactly 0, keeping the rest of the
colour. The populations differ by a factor of four — on the worst frame, 61.1% of
pixels have a negative channel but only 14.7% have negative luminance.

`clip_cost.negative_luminance_fraction` now measures exactly that, and it predicts
the regression **exactly**: of 108 frames, zero have negative luminance without a
crushed rise and zero have a crushed rise without negative luminance. The crushed
delta is a median 0.883× the negative-luminance population — a little under 1.0
because some of those pixels were already at black on the rawler path too.

And the entropy row is the same finding: `r = -0.81` between the entropy delta and
the crushed delta, with the eight worst entropy losses being the eight worst crush
frames. Among the 75 frames with **zero** negative luminance the median entropy
delta is -0.000004 bits (44 lost, 26 gained, worst -0.057). So entropy is not an
independent regression and not "noise" either — calling it noise would have been
explaining away a systematic effect (a 67-vs-36 sign count is p ≈ 0.003). It is
the crush, seen through a second metric, plus a genuinely negligible remainder.

#### Much of the negative population is noise, not exotic colour

Worth knowing before designing the fix. The frames with the largest negative
populations are the *noisiest* in the corpus — `snr10_ev` between +1.7 and +2.0
EV, meaning SNR=10 is not reached until two stops above middle grey — with `p05`
around -5 to -7 EV. Rawler's `correct_blacklevel` clips per channel in *camera*
space, so shadow noise sitting at zero in one channel goes negative in the working
space as soon as it passes through a matrix with negative off-diagonals, which the
A7C's has. Those negatives are noise wearing a gamut costume, not scene colour
outside sRGB.

This matters because the treatments differ: hue-preserving gamut mapping of noise
just turns black speckle grey, whereas a per-channel clip — rawler's behaviour —
is arguably right for it. The fitted per-frame noise model needed to tell the two
apart already exists in `noise.rs`.

#### What the fix is, and what it is not

Not "gamut-compress in scene-linear preserving hue and luminance": every
non-negative RGB triple has non-negative luminance, so no luminance-preserving
operator can map a negative-luminance pixel anywhere legal except `[0,0,0]`. Stated
that way the fix reproduces the collapse, one stage earlier. The content of the
work is a **policy for luminance ≤ 0 pixels**, in this order:

1. Floor `compress_gamut`'s anchor at `black_output_linear` rather than 0. Note
   that `mapped_norm` on line 203 is already clamped to
   `[black_output_linear, white_output_linear]` while `mapped_luminance` on line
   211 is clamped to `[0, 1]` — an inconsistency worth fixing on its own account.
   This is a one-line change, it does move default-path output (deep shadows
   below the black floor), and it therefore needs its own measured pass.
2. Split negatives by magnitude against the fitted noise floor: clip the ones that
   are noise, colour-manage the ones that are coherent.
3. Only then a scene-linear gamut operator, with the luminance ≤ 0 branch
   explicit — and note that a "just enough" per-pixel compressor is C0 but not C1
   at the gamut boundary, so gradients crossing it can band. A smooth
   distance-limited compressor avoids that but moves in-gamut colours near the
   boundary, which breaks the "owned = rawler minus clipping" isolation. That is a
   real trade and should be chosen deliberately.

This still outranks milestone 2's `ForwardMatrix`/`CameraCalibration`/
dual-illuminant work for *mechanism*, since the matrix changes which colours land
out of gamut without changing what happens to them. But any fitted thresholds in
step 3 are matrix-dependent, so build the mechanism now and defer the tuning until
after the colour science.

#### Two things this A/B cannot tell us

**The scorecard is structurally biased against the owned path on `crushed`.**
Post-`Calibrate` data has no negatives at all, so the rawler path can never crush
via this route while the owned path can only add zeros — that row was ≤ before a
single frame was rendered. Meanwhile the owned path's actual benefit, shadow and
out-of-gamut hue fidelity instead of rawler's silent hue shift, is invisible to
all four axes. A hue-angle-delta axis restricted to the out-of-gamut cohort would
be the honest instrument, and the gate will keep favouring rawler for structural
reasons until one exists.

**The saturation-multiplier exoneration is weaker than it first looked.** The
ratio against the camera moves only 1.046 → 1.050 → 1.052 across the three arms,
so nothing needs retuning *globally*. But `mean_saturation` averages over the
whole frame while the clipping's desaturation is concentrated in the above-1.0
cohort, a median 0.009% of pixels — a whole-frame mean is nearly blind to it at
that population size. The claim that survives is "the global constant needs no
change"; whether 1.20 was compensating *in highlights* needs saturation measured
on the above-one cohort alone, which no metric currently reports.

**BT.2020 helps where predicted and not where it cannot.** Out-of-range pixels
drop from a median 0.166% to 0.053% (max 66.2% → 52.2%) and `near_white` improves
head to head to 56 better / 47 worse — the clearest evidence the wide space does
something, and worth reading in preference to the against-camera row, which barely
moves (48W → 49W). `crushed` is unchanged at 0/87/21, because a camera's gamut is
not a triangle: no RGB working space eliminates negatives, and this cohort is
largely noise anyway.

### Typed colour-space images

`Image<CameraRgb>` and `Image<SceneLinear>`, with `LinearImage` now an alias for
the latter, so handing un-white-balanced sensor data to the analyser or the tone
curve does not compile. There is deliberately no escape hatch: a `retag` method
was written first and turned out to have no caller, which is the useful result —
every place the colour space changes also changes the numbers. `DisplayLinear`
and `Encoded` markers were left out because the render path goes scene-linear to
encoded `u16` inside one function without materializing a display-linear buffer,
and `tone::Rgb16Image` is already the encoded type.

### Independent and preview-guided evaluation, kept apart

A pooled median cannot distinguish the controller getting better at judging
scenes from more files happening to carry a usable preview. So: `guidance_mode`
in every sidecar (decided per file, since the oracle is automatic and the answer
differs within one run), a split `independent` / `preview_guided` scorecard in
the summary and on the console, `--no-preview` as the honest name for the
independent arm, and `tools/contact-sheet.py --guidance` to sheet one arm alone.
On the corpus the split is 39 independent / 337 preview-guided, with independent
at a +0.04 EV median key delta against preview-guided's +0.02.

`controller_version` is recorded too, frozen at `v1`. The review's freeze
discipline is adopted as policy: no new exposure heuristics until the colour core
lands. The label is what makes a later `v2` comparison mechanical — the corpus
grades already on disk say which controller produced them.

### The `subject` statistic is renamed to what it measures

`subject_display_ev` → `center_weighted_key_display_ev` throughout, schema 7. It
is `0.60 * centre median + 0.40 * frame median` with no subject detection of any
kind behind it, and the old name invited reading a large delta as "the subject is
misplaced" when the honest reading is "the centre of the frame is brighter or
darker than the camera made it" — different claims on a backlit or off-centre
composition.

### EXIF copy and sRGB ICC embedding

Output now carries its capture metadata, which `docs/PLAN.md` §1 counts as the
product rather than polish: before this, a photo library sorted an archive by file
modification date and showed no capture info at all. `src/metadata.rs` copies the
date/time group and its sub-second and time-zone companions, Make, Model, the
lens group, ExposureTime, FNumber, ISO, FocalLength, the metering/flash/exposure-
program group, Artist, Copyright and the whole GPS IFD, adds
`Software = raw-autotune <version>`, and embeds a generated sRGB v2 ICC profile.
JPEG gets APP1/APP2, TIFF an ExifIFD plus GPSInfo plus tag 34675, PNG `eXIf` plus
`iCCP`. **No new dependency**: `image` 0.25 writes the JPEG and PNG metadata
itself and rawler's MIT-licensed TIFF writer builds the EXIF structure.

Measured: Windows' own property handlers now report Date taken, Camera maker,
Camera model, Program name, Exposure time and F-stop for the JPEG and the TIFF,
where every field was previously blank; 22 tags plus the GPS block read back
across all three formats. The generated profile transforms to a reference sRGB
profile through littleCMS with a maximum channel error of 0/255 over 261 sampled
colours, checked separately in the JPEG segment, the TIFF tag and the PNG chunk.

Two traps recorded. Rawler's `write_exif_tags` copies the source `Orientation`,
but `orientation::apply_orientation` has already rotated the pixels — so the tag
is overridden to 1 explicitly. Copying it would have left every portrait frame in
the archive sideways with nothing in the pixels to show it. And an ICC
matrix-shaper TRC maps device to linear, i.e. it is the sRGB *decoding* curve: the
first version sampled `tone::srgb_encode` instead and produced a structurally
valid profile that littleCMS rendered 34/255 as 170/255. Both are covered by
tests, the second by a round-trip against `tone::srgb_encode` plus a convexity
check on the curve's direction.

`--no-metadata` restores the previous bytes exactly, asserted for all three
formats.

### Local white balance: a false invariant fixed

`whitebalance.rs`'s module doc argued that unit-luminance white points made the
correction exposure-neutral. They do not: the correction *divides* by the white
point per channel, and by Jensen's inequality the reciprocal of a non-neutral
unit-luminance vector has luminance ≥ 1. So corrected regions were being
brightened in proportion to how non-neutral the local light was — an exposure
change smuggled in by a colour operator, and precisely what the doc claimed could
not happen. A luminance-restore rescale now follows the division, Tikhonov-
regularized (`gain = before·after / (after² + ε²)`, ε = 1e-4) so it stays finite
and continuous through zero, which matters now that the owned colour path
produces genuinely negative channels. `--local-white-balance` is off by default,
so no shipped output moved; six new tests pin the invariant, one of them
documenting the old bug numerically.

### Smaller things

- `noise.rs`'s `collect_tiles` no longer materializes a full-length `Vec<f32>`
  copy of the decoded RAW to scan a few hundred KB of tiles — an avoidable ~200 MB
  peak on a 50 MP frame. Bit-identical, proven by pinning `estimate()`'s output on
  a synthetic image before and after the change with exact equality, so
  `snr10_ev`/`snr1_ev` and everything downstream of them are untouched.
- `--dump-stages DIR` writes the scene-linear intermediate at each stage as plain
  sRGB-encoded PNGs with no tone curve, so the two colour paths' highlights can be
  compared directly.
- The sidecar `limitations` list is now conditional on the colour path and on
  `--no-metadata`, because a standing "no wide-gamut working space" caveat is
  simply false under `--working-space rec2020`, and a list that lies in one
  configuration is worse than none.

### Not adopted, deliberately

The review's own source recommended two further milestone-1 items that
`docs/REVIEW-2026-07-30.md` rejects, and the verified document wins: **FujiRotate**
(X-Trans is out of scope, and rawler 0.7.2 has no such step), and **moving
sharpening before sRGB encoding** — real as a fact, but to be re-evaluated
*after* the colour core and against the pairs, not before. RCD/AMaZE demosaic
stays rejected on licence grounds: the quality implementations are GPL-3 and this
crate is MIT. *(Superseded in 0.1.18, which relicensed to AGPL-3.0-or-later and
removed that objection entirely; the demosaic is now deferred on merit, not
refused.)*

### Verification

- **Default output has not moved.** A `--dry-run --summary` over all 376 corpus
  files, diffed field by field against a 0.1.16 baseline build, shows **zero**
  behavioural differences — every analysis statistic, tone parameter, noise fit,
  preview reading and reference delta identical. The only two diffs are the
  renamed summary key itself, carrying identical values.
- **Rendered bytes identical**: 28 mixed Sony/Samsung frames render byte-for-byte
  identically to the 0.1.16 binary under `--no-metadata`, and pixel-for-pixel
  identically with metadata on (only the container gains tags).
- **Determinism**: `--jobs 8` against `--jobs 1` gives byte-identical images and
  sidecars across the 28-frame subset.
- 169 tests (164 lib + 5 integration), clippy clean.

## 0.1.16

Eight new Sony pairs shot for exactly one purpose: the brightest scenes
obtainable around the photographer's house — a white wall in direct sun among
them — because `ORACLE_TARGET_CEILING_EV` was the one guard in the program with
no paired evidence on either side. They are the first camera JPEGs in the
corpus whose subject lands above +1 EV, and they settled it: the ceiling was
wrong, in the direction and for the reason `docs/STATUS.md` had suspected.

### The evidence

Seven of the eight pairs sat within 0.06 EV of the camera untouched — bright
*scenes* were never the problem. `_DSC1291`, the wall in sun, is the first
paired frame the ceiling ever bound on: the camera renders its subject at
+1.63 EV, unclipped (0.000% at p95 +1.89), our own analyzer independently
classifies the raw `high_key` (key score 0.54), and the +1.0 clamp was leaving
the render 0.42 EV darker than the camera. A genuinely bright scene,
corroborated twice over, refused on suspicion of being a blown preview.

### Fix one: the ceiling admits corroboration

The ceiling's reasoning — "a vendor rendering more than a stop above middle
grey is probably an HDR-fused or blown preview" — keeps its force only when
the raw statistics *don't* agree with the bright preview. `analyze` now raises
the ceiling by up to +1 EV as the key score climbs from the high-key threshold
(0.32) to 0.60, smoothstepped like the chroma ramp so near-identical frames
cannot render differently. An uncorroborated bright preview still clamps to
+1.0 exactly; full corroboration still refuses anything past +2.0. The 16
corpus files the old ceiling bound on split exactly along this line: the ten
classified high-key rise, the six that are not stay clamped.

### Fix two: the oracle converges — but only brighter

Freeing the ceiling exposed a second, hidden error: the oracle inverts its
target through the *pre-oracle* curve and re-solves once, and on the shoulder
the re-solved curve no longer places the subject where that inversion promised.
`_DSC1291` still landed 0.24 EV under the oracle's ask with the ceiling out of
the way. The re-solve now iterates (fixed cap of 4, deterministic by
construction), re-inverting through each fresh curve — **but only while the
target is moving brighter.** The first full-corpus run iterated both directions
and moved 131 files, driving the 0.1.14 night frames toward the vendor
renderings the pairs had proved wrong (`_DSC1277`: -2.88 → -3.92, others onto
the -4.0 floor) — the single solve's undershoot had been quietly protective
there. The asymmetry mirrors the floor/ceiling bounds and keeps every
below-middle-grey decision bit-for-bit at its night-pair-validated 0.1.14
behaviour.

### Measured

- The 8 bright pairs: median subject delta 0.00 EV, worst 0.05; `_DSC1291`
  -0.42 → **0.00**, and the rendered pair is visually a match (wall texture
  held in direct sun, nothing clipped).
- Full corpus: 42 of 376 files change, every one moving brighter, none by more
  than the corroborated ceiling allows; 12 are the ceiling-freed high-key
  files, the rest small (≤0.06 EV) shoulder-convergence gains on bright
  normal/flat frames. Zero night, low-key or HDR frames move.
- 124 tests (4 new on the guard: uncorroborated-still-clamped, the `_DSC1291`
  case, bounded full corroboration, ramp continuity), clippy clean,
  determinism three 8-worker runs byte-identical over the bright set plus the
  ISO 65535 files.

The corpus stands at 376 files, 106 pairs. The one guard with no paired
evidence is now the zeroth: every oracle rail — floor, deviation, ceiling —
has pairs behind it.

## 0.1.15

The two remaining items from the 0.1.14 scorecard's loss column: the chroma
veil at extreme ISO, and local detail, where the camera won 64 of 98 pairs
because it sharpens its output and this program did not. Both land as automatic
defaults; between them the paired-corpus win count goes **189 → 218** out of
392 contested comparisons, with the highlight rout intact.

### Chroma denoising, stage two: luminance-guided

0.1.14 documented its own residual honestly: what survives the box filter at
extreme ISO is *low-frequency* blotching wider than any safe window, visible as
a magenta veil on the ISO 65535 dusk frames. No linear low-pass can remove it —
it occupies the same spatial band as real colour — so the fix is a prior, and
luminance is the right one: real colour boundaries coincide with luminance
boundaries; noise does not.

`src/chroma.rs` gains a second stage, a fast guided filter (He and Sun's
subsampled variant, `GUIDED_SUBSAMPLE 4`) over the colour-difference planes
with the frame's own luminance as the guide. Support is `GUIDED_RADIUS 128` px
— far beyond the 13x13 box, affordable because a guided filter's cost does not
grow with radius. `GUIDED_EPSILON 1.0e-3` was swept on the high-ISO files; it
took the ISO 8000+ saturation ratio against the camera from **1.37 → 1.27**,
and widening support from 48 to 256 px changed nothing (settled at 128), so
the residual is now regularisation-limited, not support-limited. A 1:1 crop of
the dusk frames shows the chroma confetti and veil essentially gone, leaving
monochrome grain — exactly the design contract: chroma removed, luma untouched.
The stage only runs at `automatic_strength >= 0.35` (`GUIDED_MIN_STRENGTH`), so
mildly noisy frames pay only for the box pass and clean frames still allocate
nothing.

### Output sharpening, automatic

`docs/PLAN.md` §4b ranked this the cheapest real win available: the camera won
local detail (`average_gradient`) 64-31, median 4.59 vs our 3.71, and the whole
explanation is that every camera sharpens its JPEG and we did not, at all.

`src/sharpen.rs`: an unsharp mask on **luminance only**, radius 1 px (capture
sharpening, not an effect), amount 0.75, applied after the tone curve. The
correction is added equally to all three channels, so it cannot shift a hue —
the mirror image of the chroma filter, which moves colour and provably cannot
touch luminance. Three guards:

- **Noise fade.** The amount scales by `1 - chroma::automatic_strength(snr10_ev)`
  — the same measured ramp that drives denoising, so the frames too noisy to
  sharpen are exactly the frames the denoiser is already treating, and there is
  one ramp to re-tune instead of two.
- **Soft shrinkage** (`SHRINK_KNEE 0.004`) suppresses corrections below the
  noise floor, so flat areas stay flat instead of acquiring crawling texture.
- **Per-channel headroom.** The correction may spend at most half the distance
  to black or white, measured on the outermost *channel*, not on luminance.
  The first full-corpus run guarded on luminance and paid for it immediately:
  highlights went W86 L1 → W73 L21, because clipping is per channel — a sky
  pixel at luma 0.9 with blue at 0.99 gets pushed over. Same lesson as
  0.1.12's chroma cap; it is now a comment in the code.

The amount was swept against the paired corpus with the camera's median
gradient (4.59) as the target: `--sharpen 1.0` reaches 94% of it with clipping
at 0.024% vs the camera's 1.25%, and a 1:1 halo check reads clean at 1.0 and
"processed" at 1.4. Shipped at 0.75 as the automatic amount; `--sharpen`
scales it, 0 disables.

### The scorecard, before and after both features

| axis (98 pairs) | 0.1.14 | 0.1.15 |
|---|---|---|
| highlights kept | W86 T11 L1 | **W87 T10 L1** |
| shadows kept | W26 T68 L4 | W26 T68 L4 |
| tonal detail | W46 T9 L43 | **W49 T7 L42** |
| local detail | W31 T3 L64 | **W56 T0 L42** |

Median `average_gradient` 3.71 → **4.83**, now above the camera's 4.59 — the
one axis the camera systematically won is now ours on a majority of pairs —
with corpus clipping back at 0.0000% after the per-channel fix. Highlights and
shadows did not pay for it.

### Verification

`cargo test --release` 120 tests (13 chroma, 7 sharpen among them: the
luminance-invariance, cannot-clip-or-crush, flat-field-untouched and
hue-preservation contracts are each pinned by a test), clippy clean.
Determinism: three 8-worker runs over 36 files spanning snr10_ev -6 to +2.0
(both stages inert / box only / box+guided+faded sharpen), all JPEGs
byte-identical, sidecars identical apart from the self-referential output path.
The scorecard was measured on Linux; tests, clippy and the determinism check
were run on the Windows toolchain (same pinned 1.89, same checkout).

## 0.1.14

58 more pairs (42 Sony A7C, 16 ProShot) covering ISO 100 to 12800, two 0.8-1.0 s
night frames, beach and high-variance scenes. The corpus is now 98 pairs across
368 files. This pass is mostly what they found; one thing they found was a
defect worth fixing, and two were conclusions that would have been wrong.

### Chroma noise reduction, automatic

`docs/PLAN.md` §4's second 0.2 item. At ISO 1600 and above the program was
rendering at 2.2x the camera's `mean_saturation`, and a 1:1 crop showed what
that "saturation" was: red and green speckle the camera removes and we did not.

`src/chroma.rs` splits each pixel into luminance and a colour difference, blurs
the colour difference, and recombines. The colour difference has zero luminance
by construction and blurring is linear, so **the filter cannot change luminance
at all** — it can dull a colour edge, but it cannot soften detail, shift
exposure, or move the tone controller's statistics. That guarantee is what lets
it run by default, and there is a per-pixel test for it.

Strength comes from `snr10_ev`, the frame's own fitted SNR=10 crossing, rather
than from ISO, because it is measured rather than declared and every file has
one. It separates the corpus cleanly:

```text
Sony ISO 100-200      -6.28      ProShot, all       -5.71
Sony ISO 500-1000     -3.63      Sony ISO 8000+     -1.00
Sony ISO 1600-2500    -3.08      Sony ISO 12800+    +1.94
```

Saturation relative to the camera's own JPEG, over the paired files:

| Sony band | before | after | filter |
|---|---:|---:|---|
| ISO 100-200 (n=17) | 0.943 | 0.943 | inert |
| ISO 500-1000 (n=7) | 1.100 | 1.100 | inert |
| ISO 8000-12800 (n=6) | 2.169 | **1.372** | r5, strength 0.92 |
| ISO 65535 (n=9) | 2.274 | **1.403** | r6, strength 1.00 |

Colourfulness against the camera improves with it: +21.7 -> +7.0 and
+54.5 -> +10.8 on those two bands.

Over the whole 368-file corpus the filter is active on 59 files (16%) and inert
on 309, and **every inert file renders byte-identically to 0.1.13** — it
allocates nothing on a clean frame. 368 of 368 render, 0 failures. Clipping
improves (worst frame 1.345% -> 0.923%), crushed is unchanged, determinism holds
byte-for-byte over three 8-worker runs.

`--chroma-denoise` scales the automatic strength; 0 disables it.

It does not remove everything, and the limit is understood rather than guessed:
at ISO 65535 the filter already runs at full radius and scaling it further
changes nothing, because what survives is low-frequency chroma blotching wider
than the window. A box big enough to reach it would smear colour across real
edges. That needs a multi-scale or edge-aware filter, which is future work.

### Two conclusions the pairs overturned

**The `MAX_ORACLE_DEVIATION_EV` guard is validated, not too tight.** It binds on
5 of the 42 Sony pairs, all night or high-ISO, and the numbers alone say it is
costing us up to 3.17 EV of agreement with the camera. The images say the
opposite: on those frames Sony's own JPEG is *badly underexposed* — a waterfall
at ISO 2500 rendered nearly black — and our clamped render shows the scene.
Following the camera there would have made those frames unusable. The guard was
supported by one file before; it is now supported by five, with visual evidence.

**Therefore `subject_display_ev` delta is not an error measure on its own.** It
assumes the camera is right, and on night scenes the camera is not. The
acceptance threshold `docs/STATUS.md` gained in 0.1.13 ("below 0.10 EV") holds
only for scene classes where the vendor's rendering is trustworthy, and that
document now says so. This is the main limitation of grading against camera
JPEGs and it took a night frame to expose it.

### Still open

The +1.0 `ORACLE_TARGET_CEILING_EV` question from 0.1.13 is **untested by this
batch**: the brightest camera subject in it is +0.99 EV, so nothing reached the
regime where the ceiling binds. Snow would have been the test and is not
available. A white wall in direct sun or a bright sand beach at midday would do.

Sidecar and summary schema version 5, adding the `chroma_denoise` block.

## 0.1.13

13 Sony A7C RAW+JPEG pairs were shot for this pass, closing the gap 0.1.12
recorded as its largest unvalidated surface. They confirmed 0.1.12's colour work
transfers to a second sensor, and they settled a question 0.1.12 explicitly
deferred.

### 0.1.12's saturation constant, validated on Sony

The 1.20 factor was tuned entirely on Samsung. On 13 Sony pairs the `auto`
preset now renders at a **0.981** saturation ratio against the camera's own
JPEG, against 1.011 on ProShot and 1.042 on Expert RAW. A constant fitted on one
sensor landing within 2% on another is the strongest available evidence that the
deficit it corrects was in this program's pipeline rather than in one phone's
rendering intent. No change was needed.

Highlights are where the two diverge, in our favour: over the 13 pairs we hard
clip a **0.000%** median (0.001% worst) against the camera's **3.494%** median
and 8.073% worst, at comparable near-white.

### The preview oracle is now automatic

`docs/PLAN.md` §3's first item. `--preview-exposure` was a flag defaulting to
off; it now defaults to an automatic decision and the flag is an override.
Passing `0` disables it.

**The trigger is the preview, not the file class**, which is what the pairs
corrected. `preview::MIN_PREVIEW_PIXELS` rises 30 000 -> 250 000, so a file
carrying a real rendering gets the oracle and a file carrying only an index
thumbnail does not. The corpus separates cleanly, with no threshold-fitting:

```text
Samsung Expert RAW   50.0, 24.5, 12.5, 10.0 Mpx   rendering
Sony A7C ARW                          1.745 Mpx   rendering
ProShot                               0.049 Mpx   thumbnail (256x191)
```

250 000 pixels sits five times above the largest thumbnail and seven times below
the smallest real preview. The old floor of 30 000 admitted ProShot's thumbnail
on the reasoning that it was "still the only rendering that camera provides";
the pairs show it is not a rendering, and steering by it made the median error
worse.

Subject EV against the camera's own JPEG, over all 42 pairs:

| source | preview | mean abs error, off | automatic | frames worse |
|---|---|---:|---:|---:|
| Sony A7C (n=13) | 1616x1080 | 0.64 EV | **0.03 EV** | 0 |
| Samsung Expert RAW (n=8) | up to 8160x6120 | 0.40 EV | **0.00 EV** | 0 |
| ProShot (n=21) | 256x191 | 0.31 EV | 0.31 EV, inert | 0 |

Full strength, not a blend: at 0.5 the error is halved rather than removed and
no frame was better at 0.5 than at 1.0, so there is no evidence for a partial
adoption and the default does not invent one.

Over the whole 310-file corpus, 310 rendered with 0 failures. Every one of the
287 files whose exposure moved has a real preview, and the 23 that do not are
byte-identical to 0.1.12 — the gate for this change. Highlights and shadows both
improve, because the oracle mostly darkens:

| over 310 files | 0.1.12 | 0.1.13 |
|---|---:|---:|
| clipped, max (Sony corpus) | 0.52% | **0.15%** |
| clipped, max (Samsung LinearRaw) | 1.95% | **0.01%** |
| near-white, median (Sony corpus) | 2.08% | **1.51%** |
| crushed, frames newly above 0.1% | — | **0** |

That last row is the one that mattered. 33 frames darken by more than 1 EV and
the night files land where the camera put them — the old Samsung night DNGs go
from a mean level of 88-118 to 31-35, which is the "renders night as day"
failure finally fixed on the files that produced the complaint — yet not one
frame's crushed fraction rose. The noise floor and the fifth-percentile guard in
`analyze::derive_params` are what hold the black point up, and they held.

### Known trade

On backlit high-dynamic-range interiors the oracle recovers the window at the
cost of the room: the worst mover, a doorway scene at -3.50 EV, gains the view
outside and loses the furniture to shadow. That is the camera's own choice being
reproduced faithfully, and it is the case a future local operator or scene-class
policy should improve rather than one the oracle should be blamed for. It
crushes nothing.

## 0.1.12

First pass using a corpus of RAW+JPEG pairs, as `docs/PLAN.md` §2 asks for. 29
Samsung pairs were shot for it: 21 ProShot (4080x3060 true CFA Bayer, 16-bit
uncompressed, `DngCreator`) and 8 Samsung Expert RAW (8160x6120 LinearRaw,
14-bit JPEG-XL, `BaselineExposure` +2.0).

### Grading against the camera's own JPEG

- Add `--reference` and `--reference-dir DIR`, which pair each RAW with the
  camera JPEG of the same stem, measure both the same way, and report the
  signed difference per file and its distribution across the batch. This is
  measurement only; the renderer never sees the reference.
- Add `metrics::OutputStats::mean_saturation`, the mean of `(max - min) / max`
  over pixels above 5% of full scale. Colourfulness moves with exposure as well
  as with chroma, so two renderings of one scene at different brightness are
  not comparable on it; this is a ratio and they are.
- Add `--saturation-scale`, a global multiplier on the preset's saturation, so
  the chroma path can be swept against a corpus the way `--exposure-bias`
  offsets exposure. The default 1.0 multiplies exactly, so it cannot move
  output. Gate: with the measurement machinery added but before the preset and
  cap changes below, all 29 files re-rendered byte-identically to 0.1.11 and no
  pre-existing summary field moved.
- Add `tools/contact-sheet.py`, which turns a summary into an HTML page of
  side-by-side pairs with the numbers under each, worst-first.
- Raise sidecar and summary schema versions to 4.

### The chroma deficit this found, and the fix

Exposure needed no work: over the 29 pairs the subject lands within +0.02 EV of
the camera's own placement at the median. Colour did. The `auto` preset
rendered at **0.847** of the camera's saturation, and the shortfall was flat —
the same 0.85 on both sources, and roughly constant across luminance and across
the chroma range, which is the signature of a pipeline-wide shortfall rather
than a scene-dependent one.

`auto`'s `saturation` is raised 1.02 -> 1.22 and `punchy`'s 1.06 -> 1.27, the
same 1.20 factor. `neutral` keeps 1.00: its documented job is to add no chroma
opinion. Swept over the corpus:

| `--saturation-scale` | saturation ratio, ProShot | colourfulness delta | clipped, median |
|---:|---:|---:|---:|
| 1.00 | 0.847 | -11.1 | 0.000% |
| 1.10 | 0.933 | -5.2 | 0.000% |
| **1.20** | **1.017** | **+0.0** | **0.000%** |
| 1.30 | 1.130 | +3.0 | 0.154% |
| 1.40 | 1.237 | +7.2 | 0.271% |

Two independent measures — the saturation ratio reaching 1.0 and the
colourfulness delta reaching 0 — land on the same value, and 1.20 is the last
step before gamut clipping appears.

### Highlight headroom cap in the chroma step

The Sony corpus, which has no paired JPEGs, caught what the phone corpus could
not. Chroma is expanded around the pixel's own rendered luminance, so a larger
scale drives the outermost channel past the white point the curve just placed
it under. With `highlight_norm == 1.0` the curve deliberately lands the
brightest channel *just* below white, so on a blue sky the boost spends exactly
the headroom that protection created. Raising saturation alone took the worst
Sony frame from 0.000% to 23.316% of pixels with a channel at full scale,
undoing 0.1.10.

`tone::render_pixel_local` now caps the chroma scale at the value that lands the
outermost channel on the curve's own output range. The cap's floor is the scale
the pixel would get with no saturation opinion, not 1.0 — a floor of 1.0
overrules `highlight_desaturation` and pushes chroma up on exactly the pixels
the preset wanted pulled in, which left four frames clipping more than before.

Over all 258 Sony A7C frames:

| | 0.1.11 | saturation only | 0.1.12 |
|---|---:|---:|---:|
| colourfulness, median | 36.19 | 44.47 | **44.37** |
| saturation, median | 0.229 | 0.273 | **0.272** |
| clipped, p90 | 0.011% | 11.161% | **0.008%** |
| clipped, max | 0.689% | 23.316% | **0.524%** |

The cap keeps the colour gain essentially intact while leaving hard clipping
slightly *better* than 0.1.11. On the 29 pairs the ratio lands at 1.011
(ProShot) and 1.042 (Expert RAW), with no frame clipping at all.

**Near-white rose and is not a regression, but the 0.1.10 figures are no longer
comparable.** `near_white_fraction` counts pixels with *any* channel at or above
98% of full scale, so a saturated blue sky whose blue channel sits on the
curve's white point is counted. Across the Sony corpus it goes from a 0.338%
median to 2.080%, and 58 of 258 frames now exceed 10%. Three measurements say
nothing is blown: the fraction of pixels with *all three* channels near white is
0.00% before and after, and luminance entropy (7.4986 -> 7.4989 median) and
average gradient (4.1415 -> 4.1464) are unchanged. The gradation is intact and
carried by the two channels that are not at the ceiling.

### Corrected file-class identification

`docs/STATUS.md` had `proshot.dng` and `expertraw.dng` the right way round, but
the distinction is worth stating in terms that survive a new file: ProShot
writes 4080x3060 CFA Bayer with an Android build fingerprint in `Software` and
DNGVersion 1.4 (the `DngCreator` signature) and carries only a 256x191
thumbnail; Samsung Expert RAW writes LinearRaw with JPEG-XL compression,
DNGVersion 1.7, a non-zero `BaselineExposure`, and a full-resolution JPEG
preview. Only the second is usable by `--preview-exposure`.

## 0.1.11

### Opt-in local tone adaptation

- Add `--local-tone <0..1>`, defaulting to zero. Zero follows the old render
  path exactly; a real ARW rendered byte-identically with the flag omitted and
  with `--local-tone 0`.
- Add a deterministic, full-resolution Reinhard/Zhang adaptive-surround
  implementation. Nine Gaussian scales select a local base per pixel; that
  base drives a median-anchored EV correction while the established global
  curve and hue-preserving RGB gain remain unchanged.
- Bound corrections to +1 EV shadow lift and -0.75 EV highlight compression,
  with a 0.15 EV dead band, sensor-noise-floor fade, and bright-detail guard.
- Record the selected-scale histogram, correction distribution and guard
  activity in sidecars and batch summaries.
- Add luminance entropy and average gradient to rendered-output metrics.
- Raise sidecar and summary schema versions to 3.

The synthetic suite covers constant fields, light/dark minorities, limits,
noise protection, determinism, monotonic ramps and hard edges. A
maximum-strength pass rendered all 268 available files without failure or a
correction-bound violation; it peaked at 2.05 GiB on the largest phone DNG.
Detailed measurements are in `docs/STATUS.md`.

## 0.1.10

### Auto-preset highlight protection

- Raise `auto`'s `highlight_norm` from 0.90 to 1.00. At 1.00 the brightest
  channel is protected from render-created clipping by construction.
- Add a regression test fixing that policy value.
- Correct sidecar and batch-summary `schema_version` to 2, as 0.1.9's
  changelog promised. The 0.1.9 writers accidentally continued to emit 1
  after adding preview and pooled-noise fields.

Measured by rendering all 258 Sony A7C files at 0.90, 0.95, and 1.00:

| `highlight_norm` | near-white median | p90 | max | frames above 10% | colourfulness median |
|---:|---:|---:|---:|---:|---:|
| 0.90 | 1.22% | 11.36% | 27.14% | 35 | 36.70 |
| 0.95 | 0.71% | 4.57% | 16.30% | 3 | 36.68 |
| 1.00 | **0.35%** | **1.86%** | **8.14%** | **0** | 36.66 |

The full protection costs only 0.05 points of median colourfulness and 0.04
level on an 8-bit mean, while removing every frame above the 10% near-white
threshold. All 774 renders completed without failure.

## 0.1.9

Two opt-in features, both default-off. Sidecar `schema_version` is now 2.

### Preview-driven exposure (`--preview-exposure <0..1>`)

Takes the exposure target from the camera's own embedded preview. The
controller aims every frame's median at middle grey, which across 258 Sony
files lands them all within +/-0.9 EV of it — consistent, but it renders night
as day.

- `src/preview.rs` locates previews through the TIFF directory, not by scanning
  for JPEG markers. Scanning finds Samsung's single-channel gain map appended
  after the preview, and the first end-of-image marker in a strip belongs to a
  nested EXIF thumbnail rather than the preview.
- Candidates are sorted explicitly. `find_ifds_with_filter` walks `sub_ifds()`,
  a `HashMap` whose iteration order varies per process, so relying on the order
  it returns would have made output non-deterministic.
- The preview's brightness is inverted back through the tone curve
  (`tone::inverse_map_ev`) before use: it measures display EV while the target
  is curve-input EV, a systematic error of about the curve's slope otherwise.
- Measured with the same centre weighting the analyzer applies to the raw, so
  the two are compared like for like.

Verified on the motivating file: `expertraw.dng` renders at mean level 112.2
with the oracle off, 64.8 with it on, against the vendor preview's own 63.0.
Across 268 files a preview was found for every one; the deviation cap never
binds and the asymmetric ceiling catches 6%.

### Pooled sensor noise (`--noise-scan`, `--noise-profile`, `--pool-noise`)

Frames from one camera at one ISO share a gain, so their noise estimates pool.
`--noise-scan` decodes and fits only, taking 13 seconds over 258 files against
about 4 minutes for a full pass. A profile keeps output reproducible: a file
develops identically alone or in a batch, which in-batch pooling cannot promise.

`read_variance` is deliberately not pooled — it clamps to zero on more than half
of all frames, so a group median of it would look like a measurement while being
an artifact of that clamp.

**Measured effect is small.** 245 of 258 frames pool and some floors move by up
to 5 EV, but the black point changes on only 1 file. The reason is that 0.1.8's
green-plane fix already removed most of the per-frame disagreement this was
built to correct: the ISO 100 within-group spread fell from 128.6x to 3.4x. The
mechanism is correct and validated, but on this corpus it is now nearly a no-op.

## 0.1.8

Fixes a defect in the 0.1.5 noise estimator: it was measuring the wrong colour.

- Sample the **green** CFA phase, chosen from the camera's own layout, instead
  of phase (0,0). On an RGGB sensor that phase is red, which under daylight
  carries roughly half the signal of green, starving the fit of brightness
  range. This was the cause of the 43 frames that produced no estimate.
- Replace fixed-width brightness bins with equal-count bins. Fixed widths left
  most of the range empty on any frame without bright highlights, so the tiles
  piled into the darkest few bins and failed the minimum-bin check.
- Weight the fit by `1 / variance^2`. The sampling error of a variance estimate
  grows with the variance, so unweighted least squares was dominated by the
  brightest bins and dragged the intercept negative.
- Clamp the intercept into `[0, darkest bin variance]` rather than fitting a
  parameter there is no data for.
- Replace the old failure mode with an honest one: refuse when the brightest
  bin is under 4x the darkest, since without that leverage the slope is not
  determined.

Measured over the 258-file Sony corpus:

```text
                                        before    after
estimates obtained                     215/258  257/258
log2(shot_slope) vs log2(ISO) slope     +1.154   +1.039   (theory 1.000)
  R^2                                    0.893    0.976
monotonic ISO ladder inversions         6 of 15  2 of 15
```

The single remaining refusal is a frame with 3.54 EV of dynamic range, where
the leverage guard fires correctly.

The better estimates are also *less* aggressive: the black point moved down by
a median 0.87 EV on the 33 frames that changed, because the red-plane fit had
been overstating noise and crushing more than necessary.

## 0.1.7

- Add `src/whitebalance.rs` and `--local-white-balance <0..1>`: local
  multi-illuminant white balance after fierro2009, correcting each pixel by a
  blend of detected light white points weighted by spatial and chromatic
  proximity. Off by default.
- Clustering is deterministic (fixed chromaticity grid, fixed merge order)
  rather than the paper's randomly seeded K-means, which it states is not
  repeatable.
- White points are normalized to unit luminance so the correction moves colour
  without moving exposure; the paper's version always brightens.
- Only acts when two or more chromatically distinct illuminants are found,
  since as-shot white balance already handles a single one.
- Rejects lights more than 0.22 from neutral in chromaticity. Without this the
  method rendered a campfire green: the fire is the brightest thing in frame, so
  it was read as a cast and neutralized. With it, that frame is left untouched
  while a night street scene still has its magenta cast corrected.

## 0.1.6

- Add `src/shotinfo.rs`: read ISO, exposure time and aperture from EXIF, into
  the sidecar and `--summary`.
- Validate the 0.1.5 noise model against ISO. Across 258 Sony frames the SNR=10
  crossing rises +0.910 EV per stop of ISO against a theoretical 1.00, with
  R^2 0.916 on per-ISO medians. The 11 EV across-batch spread that blocked its
  use in 0.1.5 was real ISO variation, not estimator error.
- Use it: `analyze` now takes a noise floor and will not place the black point
  below the SNR=1 crossing, so shadow range is not spent stretching pure noise.
  Binds on 12% of the batch, raising the black point by a median of 1.11 EV;
  clean frames are untouched.
- Cap that floor at the frame's 5th percentile. The estimate is validated in
  aggregate but not per frame — individual base-ISO frames disagree by up to
  7 EV — so the cap bounds how much of an image a bad estimate can crush. Worst
  case falls from +5.04 EV to +2.80 EV with no change to the median.

## 0.1.5

- Add `src/noise.rs`: per-image Poisson-Gaussian sensor noise estimation
  following kronander2013 §5, reporting the scene EV at which SNR falls to 10
  and to 1. Recorded in the sidecar and `--summary`, and available under
  `--dry-run` since it is estimated from raw samples before development.
- Noise is estimated from second differences along the quieter image axis, not
  from plain tile variance: plain variance is dominated by detail and put the
  SNR=10 crossing above sensor saturation.

The estimate is **measurement only** and does not affect rendering. It finds
that 63% of the 258-file Sony batch have their black point placed below the
SNR=10 floor, which is the effect it was added to detect — but the across-batch
spread is 11 EV and 43 files yield no estimate, so it is not yet trustworthy
enough to bound the black point. See `docs/RESEARCH_NOTES.md` for what would
validate it.

## 0.1.4

- Add `src/metrics.rs`: Hasler & Susstrunk colourfulness, plus near-white,
  hard-clipped and crushed fractions, measured on every rendered image and
  recorded in the sidecar and `--summary`. The highlight work in 0.1.3 was
  steered by an ad-hoc statistic; this replaces it with the measure the
  enhancement literature uses.
- Split "blown" (>=98% of full scale) from "literally clipped" (at full scale).
  After 0.1.3 hard clipping is near zero on the test batch, so it alone cannot
  steer tone work.
- Add `docs/RESEARCH_NOTES.md` recording which parts of the papers in
  `research/` apply and which do not.

Notable from that reading: `tone::map_ev`'s highlight branch is algebraically
identical to logarithmic image processing (LIP) scalar multiplication, and the
`highlight_norm` blend added in 0.1.3 is nnolim2018's intensity-value model.
Both were arrived at independently; neither needed changing.

## 0.1.3

- Drive the tone curve's highlights by the brightest channel rather than by
  luminance alone, controlled by the new `highlight_norm` parameter.

  A saturated blue sky carries roughly 1.7x more signal in its brightest channel
  than in its luminance, so that channel passed 1.0 long before luminance
  reached the white point. `compress_gamut` then desaturated it back into range,
  which is what turned skies flat white. Blending the curve's input toward the
  brightest channel moves that roll-off onto the curve, where it is smooth. The
  blend is inert on neutral pixels, so greys and the exposure anchor are
  unaffected.

  Measured over a 14-file Sony A7C subset: pixels pinned at 250+ fell from 5.36%
  to 2.02% of frame on average (worst file 22.3% -> 1.2%), highlight saturation
  rose from 0.193 to 0.207, and mean image level barely moved (119.5 -> 118.7).

  Preset values: neutral 1.00, auto 0.90, punchy 0.70.

## 0.1.2

- Expose the crate as a library. The `probe-*` examples now decode through
  `raw_autotune::decode_corrected`, the same path the renderer uses. Previously
  they called Rawler directly and so reported on data the program never used —
  which produced one badly wrong diagnosis before it was caught.
- Add `--summary <FILE>`: a machine-readable JSON report for a whole run, with
  per-file analysis and parameters plus batch tonal-class counts and an exposure
  distribution. Works with `--dry-run`, which is the fast way to survey a large
  batch without writing images.
- Apply DNG `BaselineExposure` to the scene-linear data. Samsung Expert RAW
  records +3 EV; without it those files develop three stops dark. Applying it to
  the data rather than folding it into the automatic exposure keeps it outside
  the controller's +/-5 EV clamp.
- Read raw chunk bytes on demand instead of loading the whole file to decide
  whether a repair is needed.

## 0.1.1

First version that actually compiles and runs; 0.1.0 was never built.

- Fix two compile errors against Rawler 0.7.2: `RawDevelop` is constructed from
  its public `steps` field rather than a nonexistent `new_with`, and the
  nonexistent `ProcessingStep::FujiRotate` was dropped.
- Add `src/ljpeg.rs`, a lossless JPEG (SOF3) decoder with restart-marker
  support, and `src/redecode.rs`, which substitutes it for streams Rawler 0.7.2
  decodes incorrectly. Rawler ignores `DRI`/`RSTn` and silently returns a
  diagonal ramp for such files; Samsung Galaxy linear DNGs are affected.
- Add `src/levels.rs`, which collapses repeating black-level patterns to one
  level per component for linear DNGs (Rawler panicked on the mismatch) and
  rescales levels whose domain disagrees with the decoded samples.
- Record every decoder correction in the JSON sidecar's `level_normalization`
  field and on stderr as a `NOTE` line.
- Add four `probe-*` examples for inspecting DNGs that misbehave.

## 0.1.0

- Initial source prototype.
- Batch discovery for Rawler-supported extensions.
- Rawler normalization, demosaic, crop, white balance, and calibration.
- f32 scene-linear intermediate.
- Sparse percentile and center-weighted analysis.
- Neutral, auto, and punchy parameter policies.
- EV-domain global view transform with hue-ratio restoration.
- Adaptive vibrance, highlight desaturation, and gamut compression.
- 16-bit TIFF/PNG and JPEG output.
- JSON decision sidecars.
- Per-file panic containment and bounded file-level concurrency.
- Optional baseline render and analysis-only mode.
