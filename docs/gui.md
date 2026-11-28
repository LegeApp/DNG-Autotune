# raw-autotune-gui

The raw-autotune GUI (formerly *JXL Batch Studio*, merged into this repository
with its history in 0.2.0): browse folders of photos (camera RAW plus
JPEG/PNG/TIFF/WebP/HEIC/BPG/…), develop RAWs with raw-autotune's deterministic
pipeline, and batch-encode to JPEG-XL, JPEG, TIFF or PNG with the photos'
metadata intact.

The GUI is immediate-mode on [liminalkit](../liminalkit) (`liminalkit-windowing`
event loop + softbuffer present, `liminalkit-shell` input/scale/clipboard,
`liminalkit-ui` widgets, `liminalkit-raster` thumbnail blits, `liminalkit-text`
labels) with its own bundled font, so it needs no system font stack and no
GPU.

## Run

```sh
cargo run --release --bin raw-autotune-gui
```

Layout: toolbar (source folder, output folder, encode) · drives/places
sidebar · wall-to-wall thumbnail browser filling the whole centre · encode
settings (RAW files only, include subfolders, previews, metadata, format,
quality slider, advanced options) · progress,
batch report and error list. The sidebar and settings pane resize horizontally by dragging
the edge they share with the browser. Double-click a photo (or Enter on
the keyboard cursor) for a
liminalview-style fullscreen viewer: arrows move through the folder, the
wheel zooms, dragging pans, Esc goes back to the browser.

- **RAW files only** narrows every listing to camera RAW files — the
  extensions the developer itself decodes (Rawler's list), so the GUI and
  the command line agree. Turning it on drops non-RAW files from the
  selection.
- **Include subfolders** makes opening a folder select its whole tree, by
  the same background walk the sidebar checkboxes run. (Without it, the
  sidebar checkboxes remain the way to select recursively.)
- **Advanced options…** swaps the browser for every `raw-autotune`
  command-line option, generated from the CLI's clap definition: switches
  are checkboxes, choices dropdowns, values text fields (blank means the
  CLI default), and each row's tooltip is the flag's full `--help` text. The
  values are turned back into flags and parsed by the CLI itself, so a bad
  value or combination shows the CLI's own error and blocks the batch. A
  unit test fails if a CLI flag is neither in the pane nor covered by a main
  control. RAW files in a batch, and RAW previews in the viewer, develop
  with these options.
- RAW files in a batch go through `raw_autotune::run_jobs` — the same batch
  the command line runs, with its memory-planned concurrency (`--jobs`),
  noise pooling and optional `--summary` — after non-RAW files, which keep
  the studio's own decode → auto-levels → encode path.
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
  drops EXIF/XMP; the ICC profile is colour, not metadata, so JPEG, PNG
  and TIFF output always embed it.
- HEIC/HEIF (`.heic`, `.heif`, `.hif`) and BPG decode with `still265` —
  pure Rust, no libheif/libbpg — and nothing encodes either format. Tiles
  and previews use its 8-bit RGB output (header probe and pixel limit before
  decoding, opt-level 3 even in dev builds); a batch takes the decoded frame
  at its own depth, so a 10-bit HEIC is declared as 10 bits in JPEG XL.
- Non-RAW sources keep what they carry (`source.rs`, rules ported from
  OpenArc): they are decoded at their own bit depth and channel count and
  encoded that way. JPEG XL declares colour instead of embedding a profile,
  and its lossy track is defined on sRGB, so a profile is classified by
  what it does to probe colours: sRGB re-issues encode as they are; a
  profile inside the sRGB gamut is converted (nothing can clip); Display P3
  and Rec.2020 are stored losslessly under their own signalling; greyscale
  is stored losslessly as one channel; alpha in use travels as an extra
  channel. Where the output cannot carry the source (JPEG and transparency,
  JPEG XL and Adobe RGB or ProPhoto, a lossy P3 JPEG that would only grow
  as lossless JPEG XL) the original is copied unchanged and the tile says
  `copied`.
- `.jxl` and `.avif` files are listed without a preview and copied byte for
  byte: JPEG XL is already the target, and nothing here decodes AVIF. A job
  that strips metadata refuses the copy instead of publishing the metadata.
- After a batch the settings pane and status bar report elapsed time,
  done/failed/skipped/cancelled counts, average output size and time per
  photo, and total output vs input size; while running, elapsed time and
  an estimate of the time left. The report clears when the next batch
  starts.
- Non-RAW files run two in flight (three on hosts with more than 16
  threads): one decodes while another encodes, which roughly doubles
  JPEG-XL throughput. RAW files then run through the library's batch,
  whose memory planner decides how many develop at once.
- Camera RAW+JPEG pairs (same folder, same filename): the JPEG is shown
  with a `paired` mark and starts deselected. A JPEG whose RAW is in the
  same batch is never encoded — the RAW always develops better — so the
  batch runs the RAW and skips the JPEG, reporting how many were skipped.
  Deselect the RAW to encode the camera JPEG instead.
- Every scrollbar drags as well as wheels. Any label that does not fit
  shows its full text in a tooltip on hover.
- The quality slider is a 1–100 SSIMULACRA2 minimum score for JPEG-XL
  (100 = lossless; default 90, the CLI's default); JPEG uses it directly;
  TIFF and PNG are lossless and hide it. RAW sources keep 16 bits in TIFF,
  PNG and (by default) JPEG-XL.
- Output defaults to the desktop (as the OS names it), falling back to
  `~/Desktop`, `$HOME`, then the cwd.
  An output name that already exists gets a `-2`, `-3`, … suffix instead
  of overwriting, so same-stem siblings and re-runs never clobber.

## Licence

`raw-autotune-gui` as distributed is effectively AGPL-3.0-only; see the GUI
table in [THIRD_PARTY.md](../THIRD_PARTY.md).

## Tests

```sh
cargo test --release --bin raw-autotune-gui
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
