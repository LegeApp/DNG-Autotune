# JXL Batch Studio

Batch photo studio: browse folders of photos (JPEG/PNG/TIFF/WebP/HEIC/BPG/…
plus RAW), develop with deterministic autotune, and batch-encode to JPEG-XL or
JPEG with the photos' metadata intact.

The GUI is immediate-mode on [liminalkit](../liminalkit) (`liminalkit-windowing`
event loop + softbuffer present, `liminalkit-shell` input/scale/clipboard,
`liminalkit-ui` widgets, `liminalkit-raster` thumbnail blits, `liminalkit-text`
labels) with its own bundled font, so it needs no system font stack and no
GPU.

## Run

```sh
cargo run -p jxl-batch-studio
```

Layout: toolbar (source folder, output folder, encode) · drives/places
sidebar · wall-to-wall thumbnail browser filling the whole centre · encode
settings (autotune, metadata, format, SSIMULACRA2 quality slider) · progress,
batch report and error list. The sidebar and settings pane resize horizontally by dragging
the edge they share with the browser. Double-click a photo (or Enter on
the keyboard cursor) for a
liminalview-style fullscreen viewer: arrows move through the folder, the
wheel zooms, dragging pans, Esc goes back to the browser.

- Source folders can be picked with the file dialog or browsed in the
  sidebar, which lists mounted drives (external media included), user
  places, bookmarks, and a lazy folder tree.
- Selection spans folders. Every sidebar folder has a tri-state checkbox
  (empty / some / all) that selects every photo in its whole subtree —
  walked on a background thread (an ellipsis shows while it runs; click
  it again to cancel), skipping hidden/system folders and links, capped at
  20 000 folders / 200 000 photos — and each row shows how many photos
  below it are selected. A folder reads as fully selected only once its
  subtree is known. Tiles still deselect single files (click,
  Space, or the tile checkbox), and Select all / Select none / Ctrl+A act
  on the open folder. Until anything is picked explicitly, opening a
  folder selects it and replaces the previous auto-selection, so the
  single-folder flow is unchanged. The toolbar and browser header show
  e.g. `4 folders selected · 312 photos`, with Clear all. A multi-folder
  batch keeps the folder structure by default: the output folder mirrors
  the source folders below their common parent (`Trip/Day1` and
  `Trip/Day2` become `Day1` and `Day2`; across drives the full path,
  drive letter first).
- Thumbnails decode on a thread pool (one worker per core, up to eight)
  pulling from one queue, visible tiles first. JPEGs decode at reduced
  DCT scale (jpeg-decoder), RAW files show the camera's embedded JPEG
  preview instead of a placeholder, EXIF orientation and ICC profiles are
  applied, and decoded tiles are cached (≈320 MB, LRU) across folder
  switches. The viewer decodes JPEGs straight at screen size; RAWs
  develop on demand (or show the embedded preview with autotune off).
- Browsing works while a batch runs: batch state is keyed by path, the
  batch runs on its own thread (viewer previews never wait behind it),
  and the thumbnail pool keeps one lane beside the batch, taking back a
  share of threads each time a batch worker runs out of files and all of
  them when it ends. The batch can be cancelled (files in flight finish).
- Metadata is preserved by default: EXIF (capture date/time, camera,
  lens, exposure, GPS; maker notes too, except for RAW) goes into the JPEG-XL `Exif` box or
  JPEG `APP1`, XMP into an `xml ` box or XMP `APP1`, and outputs inherit
  the source's file date. Pixels are turned upright and the EXIF/XMP
  orientation reset to 1 (dimensions corrected, stale rotated thumbnail
  dropped). Sources: `image` decoders for JPEG/PNG/WebP, an IFD rebuild
  for TIFF, HEIF `Exif`/XMP items and `colr` profiles for HEIC, BPG
  extension blocks, and raw-autotune's own EXIF for RAW (rebuilt from the
  RAW's tags: camera, lens, exposure, capture time, GPS). *Strip metadata*
  drops EXIF/XMP; the ICC profile is colour, not metadata, so JPEG output
  always embeds it and JPEG-XL output (signalled as sRGB) is converted to
  sRGB with moxcms instead of being mis-tagged.
- HEIC/HEIF (`.heic`, `.heif`, `.hif`) and BPG decode with `still265`
  from [bpg-rs](../bpg-rs) — pure Rust, no libheif/libbpg — following
  image-viewer's usage (root API, `rayon` feature, header probe and pixel
  limit before decoding, opt-level 3 even in dev builds).
- After a batch the settings pane and status bar report elapsed time,
  done/failed/skipped/cancelled counts, average output size and time per
  photo, and total output vs input size; while running, elapsed time and
  an estimate of the time left. The report clears when the next batch
  starts.
- The batch keeps two files in flight (three on hosts with more than 16
  threads): one file decodes or develops while another encodes, which
  roughly doubles JPEG-XL throughput. RAW develops still run one at a
  time. Each extra in-flight file costs roughly 1.8 GB of peak memory on
  10 MP photos.
- Camera RAW+JPEG pairs (same folder, same filename): the JPEG is shown
  with a `paired` mark and starts deselected. A JPEG whose RAW is in the
  same batch is never encoded — the RAW always develops better — so the
  batch runs the RAW and skips the JPEG, reporting how many were skipped.
  Deselect the RAW to encode the camera JPEG instead.
- Every scrollbar drags as well as wheels. Any label that does not fit
  shows its full text in a tooltip on hover.
- The quality slider is a 1–100 SSIMULACRA2 minimum score for JPEG-XL
  (100 = lossless); JPEG uses it directly.
- Output defaults to `~/Desktop`, falling back to `$HOME`, then the cwd.
  An output name that already exists gets a `-2`, `-3`, … suffix instead
  of overwriting, so same-stem siblings and re-runs never clobber.

## Effective license set

The combined binary is distributed under **AGPL-3.0-only** (see `Cargo.toml`).

| Component | License | Notes |
|---|---|---|
| `src/jobs.rs`, `src/app.rs`, `src/main.rs`, `src/fonts.rs`, `src/metadata.rs` | AGPL-3.0-only | studio code |
| `src/places.rs` | GPL-3.0-or-later | copied verbatim from `image-viewer/src/places.rs`; combined into this AGPL-3.0-only binary under GPLv3 §13, which permits conveying a GPLv3+AGPLv3 combination under AGPLv3 |
| `raw-autotune` (path dep) | AGPL-3.0-or-later | what makes the binary AGPL |
| `liminalkit-shell`, `liminalkit-windowing`, `liminalkit-ui`, `liminalkit-raster`, `liminalkit-text` (path deps) | MIT OR Apache-2.0 | |
| `jpxl` (path dep) | MIT | |
| `still265` (path dep, `../bpg-rs`) | GPL-2.0-or-later | BPG + HEIC decoder (carries translated x265 code); "or later" admits GPLv3, combined under GPLv3 §13 like `places.rs` |
| `jpeg-decoder 0.3` | MIT OR Apache-2.0 | DCT-scaled thumbnail decoding |
| `moxcms 0.8` | BSD-3-Clause OR Apache-2.0 | ICC → sRGB conversion |
| `memchr 2` | Unlicense OR MIT | embedded-preview scan |
| `rfd =0.17.2` | MIT | crates.io folder picker |
| `image 0.25` | MIT OR Apache-2.0 | |
| `sysinfo 0.37` (disk) | MIT | drive enumeration |
| `directories 6.0` | MIT OR Apache-2.0 | places + bookmarks file |
| `anyhow 1.0` | MIT OR Apache-2.0 | |
| `assets/DejaVuSans.ttf` | Bitstream Vera + Arev (permissive) | bundled UI font |

## Tests

```sh
cargo fmt && cargo check && cargo test
```

The `jobs.rs` worker/encode tests (including a threaded
batch run, a cancelled batch, a parallel same-stem batch that must never
share an output, thumbnail-pool and one-lane pool runs, EXIF orientation
and EXIF-in-JXL round trips, and a JXL round-trip through an
independent decoder), the `metadata.rs` EXIF/XMP patch and rebuild tests, the `places.rs` navigation tests, font
parse/coverage tests, and GUI unit tests for the pure layout/hit helpers
(`fit_rect`/`cover_rect`, slider mapping, scrollbar drag mapping, viewer
pan clamping, cursor stepping, tooltip truncation and wrapping,
output-dir fallback, the multi-folder selection model and recursive
folder checkboxes (subtree walk, cancel, output mirroring), batch report/ETA formatting, browsing mid-batch, double-click open,
pane divider drags/clamping/hover cursor, RAW+JPEG pair suppression)
plus headless full-frame browser and viewer render smoke tests.
