# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A batch RAW developer in Rust: fully automatic RAW→JPEG/TIFF/PNG/JPEG XL
rendering for archiving, replacing the camera's internal JPEG engine — not an
interactive editor. One package, three front ends: the library (black-box API
re-exported at the crate root, `src/lib.rs`), the `raw-autotune` CLI
(`src/main.rs`, a thin layer over `src/batch.rs`) and `raw-autotune-gui`
(`src/bin/raw-autotune-gui/`, formerly JXL Batch Studio; its Advanced pane is
generated from `cli::Cli`, so a new flag needs no GUI work — but its test fails
until the flag is either in the pane or listed in `advanced::MAIN_CONTROLS`).
Target sources: Sony A7C ARW, Samsung S24+ Expert RAW / Pro mode DNG,
ProShot DNG. `docs/PLAN.md` is the current development plan; `docs/STATUS.md`
records what actually works per source and the standing verification steps.

## Commands

```bash
cargo build --release          # Rust 1.97 (still265), pinned in rust-toolchain.toml
cargo run --release --bin raw-autotune-gui
cargo test --release           # full suite; RAW-backed cases skip without raw/
                               # (or set RAW_AUTOTUNE_TEST_RAW=<a .dng/.arw>)
cargo test --release <name>    # single test by substring
cargo clippy --lib --bins --release
```

Debug probes (library examples that use the *corrected* decode path — see
"Determinism and invariants" below for why that matters):

```bash
cargo run --release --example probe-decode -- file.dng dump.png --raw   # what Rawler alone produced
```

Typical runs, batch survey (`--dry-run --summary`) being the main analysis tool:

```bash
raw-autotune raw-folder --output processed --format jpeg --jobs 4
raw-autotune raw-folder --dry-run --summary survey.json
```

Test RAW files live under `raw/` (not distributable, ~258 A7C ARWs + a few
phone DNGs).

## Regression gate — run after any change

From `docs/STATUS.md`, in this order:

1. **Output must not move when new features are off**: run
   `--dry-run --summary after.json` over the corpus and diff field-by-field
   against a before-run (ignore `elapsed_ms`).
2. `cargo test --release` and clippy.
3. Determinism: same input, repeated runs with `--jobs 8`, byte-identical
   sidecars.

New opt-in features must be byte-identical to the old path at strength 0
(e.g. `--local-tone 0` is guaranteed byte-identical to omitting it).

## Architecture

Data flow, one file at a time (`pipeline::process_job` orchestrates; panics
per file are caught so a batch survives bad inputs):

1. **Decode + repair** — `rawler::decode_file`, then `lib.rs::apply_corrections`:
   `redecode.rs` decides whether to substitute the in-house lossless-JPEG
   decoder (`ljpeg.rs`) for Rawler's broken one, and `levels.rs` reconciles
   black/white levels. Every repair is recorded in the sidecar's
   `level_normalization` field.
2. **Develop to scene-linear RGB** — Rawler's `RawDevelop` step list with
   `ProcessingStep::SRgb` deliberately omitted; this crate owns the view
   transform.
3. **Analyze** — `analyze.rs` samples EV percentiles/statistics, classifies
   tonality, and chooses `ToneParams` per preset. `noise.rs` fits a per-frame
   sensor noise model that bounds the black point; `noiseprofile.rs` pools it
   per camera/ISO. `preview.rs` optionally extracts the camera's embedded
   preview as an exposure oracle.
4. **Optional local operators** — `whitebalance.rs` (multi-illuminant, opt-in)
   and `localtone.rs` (Gaussian-surround local exposure, opt-in, memory-heavy).
5. **Render + write** — `tone.rs` applies the hue-preserving, middle-gray-
   anchored view transform; `metrics.rs` measures the output; `output.rs`
   writes the image plus a JSON sidecar (`types.rs` defines the schema;
   bump `REPORT_SCHEMA_VERSION` when changing it).

The crate is a library so the `probe-*` examples exercise the exact decode
path the binary uses.

### What came over from OpenArc (retired 2026-11)

Four things sit beside the RAW pipeline and never touch a render:

- `src/bin/raw-autotune-gui/source.rs` — non-RAW sources in a GUI batch,
  decoded at their own depth, channels and colour space and never narrowed
  (`source_fidelity` tests). `.jxl` and `.avif` are copied byte for byte
  (`passthrough` tests). HEIC/HEIF and BPG are decoded with `still265`, a
  batch at the frame's own depth; `still265` is for decoding only, and no
  code path may call its encoder outside test fixtures (decision
  `raw-autotune.decision.still265-decodes-only`).
- `src/history.rs` — the per-user SQLite encode history, keyed by the
  source's SHA-256. Off in `RunOptions` unless the CLI or GUI turns it on;
  set `RAW_AUTOTUNE_HISTORY_DB` in anything that must not touch the real one.
- `src/video.rs` — the ffprobe classifier behind `--video-report`. It flags
  videos and never encodes; no code path may spawn `ffmpeg`. The module's
  name is provisional, so keep everything video-related inside it.
- `src/phone.rs` and `crates/winmtp` (Windows only) — phone detection and
  incremental import, surfaced as PHONES in the GUI sidebar. Imports never
  overwrite or delete.

Nothing here compresses a byte stream of its own; if something ever does, it
uses LZMA2, never ARC (decision `raw-autotune.decision.lzma2-not-arc`).

## Determinism and invariants

- **Determinism is a product property.** No random seeds, no dependence on
  batch composition or thread scheduling in the render path. `--pool-noise`
  is the one documented exception; `--noise-profile` is the reproducible
  route.
- A file must develop identically alone or in a batch.

## Known traps (hard-won; full list in docs/STATUS.md and docs/KNOWN_LIMITATIONS.md)

- **Rawler 0.7.2 silently mis-decodes lossless-JPEG DNGs that use restart
  intervals** (Samsung linear DNGs): output is a smooth diagonal ramp,
  reported as success. `ljpeg.rs`/`redecode.rs` exist for this; if a new
  camera produces gradient-looking garbage, look there first.
- **Never locate embedded previews by scanning for JPEG markers** — Samsung
  appends a gain map in the same strip and the preview embeds a thumbnail
  whose EOI comes first. Use the TIFF directory (see `preview.rs`).
- `tiff.root_ifd().find_ifds_with_tag(...)` only sees the first IFD; use the
  `TiffReader` trait method to reach chained/Sony preview IFDs.
- **Sort IFD candidates explicitly** — `find_ifds_with_filter` walks a
  `HashMap`, so its order is nondeterministic per process.

## Docs and research

- `docs/RESEARCH_NOTES.md` — which parts of the papers in `research/` apply
  and which do not. Read it before implementing anything from a paper.
- `CHANGELOG.md` records every change with the measurement that justified it;
  keep doing that.
- In `research/`, read the markdown conversions in `research/markdowns/`;
  do not read the PDFs in `research/original-pdfs-*` (the directory name says
  so — it wastes tokens).
