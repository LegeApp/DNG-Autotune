# Warm-light blackout correction — 2026-10-06

The dark cyan/black patches reported in `_DSC1190.jxl` and `_DSC1219.jxl`
reproduce in raw-autotune's PNG output from the original Sony ARWs. JPEG XL
encoding is not required. Originals and camera JPEGs came from
`/media/dk/disk/DCIM/100MSDCF`; local diagnostic copies are retained in
`.agent/scratch/blackouts/inputs` so the SD card can be removed.

Baseline is the existing working tree at `8c6370b5`, including its pre-existing
denoising optimizations and highlight edits. Those unrelated edits are preserved.
Builds use the `debug-release` profile and ordinary automatic rendering options.

## Attribution and correction

`--dump-stages` places the broad patches between scene-linear development and
`02-after-chroma`. Rendering `_DSC1219` with only `--chroma-denoise 0` removes
the patches while retaining highlight reconstruction, local tone, and gamut
mapping. Camera JPEGs have no corresponding cyan patches.

The guided denoiser fits colour differences `C = RGB - Y` to a compressed
luminance guide `g = max(Y,0)/(max(Y,0)+MID_GRAY)`. Unbounded `C` is nonlinear
in bounded `g`: the bright lamp drives a large slope and negative intercept,
which reverses the colour in its darker surroundings.

For the existing guided path, colour is now divided by `max(Y,0)+MID_GRAY`
before either filtering stage, then multiplied back before recomposition.
For a constant-chromaticity light, the target becomes affine in the guide.
Zero-luminance chroma remains zero-luminance under this scaling, so original
per-pixel luminance is retained. No mask, lamp classifier, clipping rule, new
threshold, or full-frame buffer was added. The box-only and inactive paths
remain unchanged. Automatic profile: `archive-auto-v8` → `archive-auto-v9`.

## Reproduction

```sh
cargo test --profile debug-release --lib warm_light_does_not_turn_its_surround_cyan -- --nocapture
```

Before the correction, the 384×64 smooth warm-light fixture fails immediately:
`[0.01, 0.01, 0.01] -> [-0.032416135, 0.018717423, 0.04854527]`.
After correction it passes, including its per-pixel luminance check.
See [red output](regression-red.log) and [denoising tests](chroma-tests.log).

The original-image gate takes seconds after rendering:

```sh
target/debug-release/raw-autotune \
  .agent/scratch/blackouts/inputs/_DSC1190.ARW \
  .agent/scratch/blackouts/inputs/_DSC1219.ARW \
  --format png --sidecar --jobs 1 --output .agent/scratch/blackouts/after
python3 docs/evidence/warm-light-blackouts-20261006/check_surrounds.py \
  .agent/scratch/blackouts/after
```

The gate measures fixed lamp-surround crops at 1600×1067 after a two-pixel blur
to exclude isolated sensor speckle. It rejects broad dark cyan patches, allowing
up to 1,499 residual pixels per crop. This is a sample-specific diagnostic;
visual comparison and the synthetic regression are also required.

| Crop | Before | Corrected | Camera JPEG |
| --- | ---: | ---: | ---: |
| `_DSC1190` | 4,762 | 0 | 0 |
| `_DSC1219` | 27,748 | 792 | 0 |

The original renders fail this gate; corrected renders pass. The broad inverted
patches are visibly gone in both comparisons:

- [1190 before / corrected](1190-before-after.jpg)
- [1219 before / corrected](1219-before-after.jpg)

Full-resolution corrected PNGs are also saved in
`/home/dk/Desktop/raw-autotune-blackout-fix-20261006/`. Existing JXLs were not replaced.

## Controls and validation

- Byte-identical PNGs on `_DSC1236` (daylight), `_DSC1289` (previous sky case),
  `_DSC1291` (very bright), and Samsung `20260729_144859.dng`.
  See [hashes](controls.json).
- Guided-denoised `_DSC1310` and `_DSC1325` change. Visual comparison shows
  reduced lamp-adjacent false colour without a new broad halo or scene-wide
  exposure shift: [night](1310-control.jpg), [interior](1325-control.jpg).
  This is a six-frame control sample, not an exhaustive corpus claim.
- Both corrected original-image PNGs are byte-identical with
  `RAYON_NUM_THREADS=1` and the default pool: [hashes](determinism.json).
- All 12 chroma tests pass, including luminance preservation, uniform colour,
  speckle/blotch reduction, edge preservation, and the existing bitwise test
  of the optimized guided-filter kernel.
- Full `cargo test --profile debug-release --all-targets` has one failure:
  `synthetic::tests::harmonic_bench_exposes_absolute_quality_across_fixture_families`,
  on `FullyClippedCore` with peak-luminance ratio `0.7435188`.
  A separate source copy using pre-fix chroma and types reproduces the same
  failure and metrics ([baseline](baseline-synthetic.log), [current](all-tests.log)).
  That test does not run chroma denoising. It remains an unrelated existing issue.
- Re-running all targets with only that test skipped passes **411 tests**
  ([output](remaining-tests.log)).
- `cargo clippy --profile debug-release --all-targets -- -D warnings` passes
  ([output](clippy.log)).
- `rustfmt --edition 2024 --check src/chroma.rs src/types.rs` passes.
  Whole-tree formatting still reports pre-existing differences only in
  `src/raw_highlight.rs` ([output](fmt.log)); those edits were preserved.

AKR build/check and final Git status are captured in [handoff](handoff.txt).
