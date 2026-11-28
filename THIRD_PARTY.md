# Third-party notices

This source package does not bundle third-party model files or compiled
libraries. Cargo retrieves its dependencies when the project is built.

## This project's own licence

**AGPL-3.0-or-later** since 0.1.18 (MIT before that); see `LICENSE`. The change
was made so that GPL-family RAW tooling stops being off limits — see
`CHANGELOG.md` 0.1.18. Since the program itself is now strong-copyleft, the
practical distribution question is no longer "may we use this dependency" but
"have we met the obligations of everything we ship", which is what the rest of
this file is about.

## Rawler

- Project: `dnglab/dnglab`, crate `rawler`
- Version selected here: 0.7.2
- License declared by the crate: LGPL-2.1

Rawler provides RAW container decoding, metadata, camera data, decompression,
the diagnostic PPG path, and uncommon-CFA fallback demosaics.

Rust commonly links crate code into the resulting executable. Anyone
redistributing compiled binaries should review the LGPL-2.1 obligations and
include the applicable notices/source or relinking provisions required for the
chosen distribution method. This file is not legal advice.

Linking an LGPL library from a copyleft program is the case the LGPL was written
for, so this crate being AGPL-3.0-or-later raises no new question here. Note that
nothing in this project copies Rawler source into its own files: `src/ljpeg.rs`
and `src/color.rs` reimplement behaviour Rawler gets wrong, written from
specifications and from the observed defect, not transcribed. That was originally
a licence necessity and is now merely good hygiene — it keeps the provenance of
every file in `src/` unambiguous.

## Adobe DNG specification

`src/dngcolor.rs` implements the public DNG color-processing model from the
Adobe Digital Negative specification; it does not copy Adobe DNG SDK source.
Adobe's DNG patent license requires the following notice for compliant
implementations:

> This product includes DNG technology under license by Adobe.

## Lensfun

- Project: `vdavid/lensfun-rs`, crate `lensfun`
- Version selected here: 0.7.0 (pinned exactly)
- Code license declared by the crate: LGPL-3.0-or-later
- Bundled Lensfun XML calibration database: CC-BY-SA 3.0

Lensfun supplies the opt-in exact camera/lens profile matcher and the distortion
and transverse-chromatic-aberration coordinate transforms. The calibration
database is the work of the upstream Lensfun community. Redistributors must
retain its attribution and ShareAlike terms; see the crate's `NOTICE` and
`data/db/README.md` in the Cargo source package.

## faer

- Project: `sarah-ek/faer-rs`, crate `faer`
- Version selected here: 0.24.4
- License declared by the crate: MIT

faer supplies the pure-Rust sparse Cholesky factorization used by the opt-in
harmonic highlight experiment for bounded fully clipped regions. Default
features are disabled; only `std` and `sparse-linalg` are enabled.

## jpxl (JPEG XL encoder)

- Project: `jpegXL-rs/JPXL`, crate `jpxl` (path dependency)
- License: MIT

Pure-Rust JPEG XL encoder behind `--format jxl` and the GUI's JPEG-XL output.

## rusqlite and SQLite (encode history)

- Project: `rusqlite/rusqlite`, crate `rusqlite` with the `bundled` feature
- Version selected here: 0.40 (`libsqlite3-sys` 0.38)
- License declared by the crate: MIT
- SQLite itself, compiled in by `libsqlite3-sys`: public domain

The per-user encode history (`src/history.rs`) used by the CLI and the GUI.
`bundled` compiles the SQLite amalgamation into the binary, so no system
library is needed and none is linked.

## winmtp (Windows phone import)

- Project: `daladim/winmtp`, crate `winmtp` 0.3.1, vendored as `crates/winmtp`
  (OpenArc's copy, as found there — whether it differs from the published
  0.3.1 was not checked — plus one elided lifetime written out here to keep
  the build warning-free)
- License: MIT (`crates/winmtp/LICENSE.md`), compatible with
  AGPL-3.0-or-later; redistributors keep its copyright notice
- Built for Windows targets only (`[target.'cfg(windows)'.dependencies]`);
  it pulls in `windows` 0.58, `widestring` 1 and `thiserror` 2, all
  MIT OR Apache-2.0

Safe wrappers over the Windows Portable Devices (MTP) COM API, used by
`src/phone.rs` to list and read a phone's files. Nothing writes to the device.

## GUI (`raw-autotune-gui`)

The GUI binary links the following on top of everything above. Its effective
licence as distributed is **AGPL-3.0-only**: `still265` and `places.rs` are
"or later" GPL code, which GPLv3 §13 lets be conveyed combined with AGPLv3
work under the AGPLv3.

| Component | License | Notes |
|---|---|---|
| `src/bin/raw-autotune-gui/{app,jobs,main,fonts,metadata,advanced,source,history_ui}.rs` | AGPL-3.0-or-later | this project's GUI code (formerly JXL Batch Studio) |
| `src/bin/raw-autotune-gui/places.rs` | GPL-3.0-or-later | copied from `image-viewer/src/places.rs`; the phone rows were added here |
| `liminalkit-shell`, `-windowing`, `-ui`, `-raster`, `-text` (path deps) | MIT OR Apache-2.0 | immediate-mode GUI toolkit, software rendering |
| `still265` (path dep, `../still265`) | GPL-2.0-or-later | BPG + HEIC decoder (carries translated x265 code); only its decoder is called |
| `jpeg-decoder 0.3` | MIT OR Apache-2.0 | DCT-scaled thumbnail decoding |
| `moxcms 0.8` | BSD-3-Clause OR Apache-2.0 | ICC profile classification and conversion to sRGB |
| `memchr 2` | Unlicense OR MIT | embedded-preview scan |
| `rfd =0.17.2` | MIT | folder pickers |
| `sysinfo 0.37` (disk) | MIT | drive enumeration |
| `directories 6.0` | MIT OR Apache-2.0 | places, bookmarks, default output folder |
| `assets/fonts/DejaVuSans.ttf` | Bitstream Vera + Arev (permissive) | bundled UI font |

## Other Rust dependencies

The direct dependencies are listed in `Cargo.toml`. Their transitive dependency
set is determined by Cargo. Before public binary distribution, generate and
review a complete license inventory with a tool such as `cargo-about` or
`cargo-deny`, and retain all required notices.
