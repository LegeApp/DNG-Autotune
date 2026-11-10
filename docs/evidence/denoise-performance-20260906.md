# Denoising simplification measurements — 2026-09-06

Baseline: source at `8c6370b5c04e2f3ef67a26e79bd5a3281e2ec365`.
Candidate: this working-tree change. Windows, rustc 1.89.0, Cargo
`debug-release` profile (optimized, no LTO), deterministic synthetic RGB input,
full denoising strength, Rayon pools of one or eight threads.

## Changes

- Chroma: downsample channels directly from interleaved RGB, release guide-fit
  intermediates, retain only reduced-resolution coefficient pairs, and evaluate
  all channels plus zero-luminance reprojection in one output pass.
- Luma: reuse mean-square/variance/slope and mean/intercept storage, release
  consumed buffers, and reuse the mean-slope plane for the output. Replace two
  per-pixel atomic report increments with local wrapping integer sums and a
  reduction. Per-pixel quantization and floating-point arithmetic order remain
  the same.
- The production batch memory budget is unchanged. These isolated measurements
  do not replace a corpus-wide peak-RSS sweep of the full pipeline.

## Timing

Use `cargo build --profile debug-release --example bench-chroma`, then run
`target/debug-release/examples/bench-chroma.exe THREADS WIDTH HEIGHT REPEATS`
for chroma, or append `luma`. One warmup is discarded. Input cloning and output
hashing are outside the timer; report serialization is inside it.

The baseline executable was built before editing either production filter.
The same benchmark source and compiler settings were used for the candidate.

First comparison, median elapsed milliseconds:

| Filter | Image | Threads | Baseline | Candidate |
|---|---|---:|---:|---:|
| Chroma | 1536 × 1024 | 1 | 175.504 | 170.906 |
| Chroma | 1536 × 1024 | 8 | 44.955 | 46.386 |
| Luma | 1536 × 1024 | 1 | 71.794 | 66.336 |
| Luma | 1536 × 1024 | 8 | 63.357 | 18.381 |
| Chroma | 6000 × 4000 | 8 | 754.593 | 738.145 |
| Luma | 6000 × 4000 | 8 | 904.762 | 249.353 |

The small-image measurements used five timed iterations. The first full-size
baseline used three and the candidate used five. Some initial candidate timing
overlapped integration-test execution. A subsequent sequential comparison after
tests finished used five timed iterations for both executables:

| Filter, 6000 × 4000, eight threads | Baseline median | Candidate median |
|---|---:|---:|
| Chroma | 666.663 ms | 621.748 ms |
| Luma | 1247.319 ms | 238.903 ms |

Second comparison sorted samples, milliseconds:

```text
chroma baseline: 650.2238, 663.9092, 666.6630, 887.4291, 951.7542
chroma candidate: 601.7200, 613.0168, 621.7482, 709.1579, 814.8663
luma baseline: 917.6682, 920.0519, 1247.3195, 1313.4938, 1365.3732
luma candidate: 233.6639, 234.0115, 238.9025, 244.6918, 249.6081
```

Luma's elapsed-time improvement is substantial (3.6–5.2× at 24 MP/eight
threads across these batches). Chroma timing is variable and its main established
benefit here is memory reduction. These are isolated filter timings, not total
RAW-development speedups or CPU-time measurements.

## Memory

Separate processes ran the same 6000 × 4000/eight-thread benchmark with three
timed iterations. PowerShell polled `Process.PeakWorkingSet64` every 20 ms,
retaining its maximum while the process was alive. This is a sampled process
working-set high-water mark, including the original fixture and its working copy,
not allocator accounting or a full-development RSS measurement.

| Filter | Baseline bytes | Candidate bytes | Reduction |
|---|---:|---:|---:|
| Chroma | 1,528,582,144 | 1,444,560,896 | 84,021,248 bytes / 80.1 MiB |
| Luma | 1,637,654,528 | 1,157,697,536 | 479,956,992 bytes / 457.7 MiB |

## Pixel and report identity

SHA-256 over all output channels' little-endian `f32::to_bits()` bytes matched
before/after, including the one/eight-thread small-image comparisons:

| Filter | Image | SHA-256 |
|---|---|---|
| Chroma | 1536 × 1024 | `4e41fb02d75794a5b1acb8fe773c8d565eb103ea195d80e88ca13a41c6c73aa9` |
| Luma | 1536 × 1024 | `0e74cf33e1e873dd479cce0038e8c25c438dd22d1e53556ab01e3ffe7a3ee25d` |
| Chroma | 6000 × 4000 | `507b82a12abb57673a9d08976b44d728076257b55ff6dc8a354815bc83d4ed31` |
| Luma | 6000 × 4000 | `985144c1ba81ded8ac0a2d934ed761b59459f483475a8fe021b8f8e495e9519b` |

Every serialized report field also matched. Full-size reports:

```json
{"strength":1.0,"radius":6,"guided":true,"snr10_ev":1.0,"mean_chroma_before":0.14624715,"mean_chroma_after":0.1462361}
{"strength":1.0,"radius":3,"epsilon":0.00084495544,"snr10_ev":1.0,"mean_abs_correction_ev":0.008116353}
```

The regression tests retain the previous implementations in
`tests/support/chroma_reference.rs` and `tests/support/luma_reference.rs`.
Chroma compares float bits across fallback/minimum sizes, ragged boundaries,
narrow grids, different radii, and one/eight threads. Luma compares output bits
and reports across dark/negative noisy samples and multiple sizes/thread counts,
including its previous buffer allocation and atomic-report implementation.

`cargo test --profile debug-release --all-targets --quiet` passed: 391 library
tests and 19 integration tests, zero failures.

Strict Clippy passed for the library, binaries, integration tests, and benchmark:
`cargo clippy --profile debug-release --lib --bins --tests --example bench-chroma -- -D warnings`.
The all-target variant reports three existing warnings in the untouched
`examples/probe-highlight-gt.rs`: `type_complexity` at lines 45 and 157,
and `too_many_arguments` at line 148. These were not suppressed or changed.
`cargo fmt --all -- --check` and `git diff --check` passed.
After the final lint-only expression cleanup, the targeted luma bitwise/report
reference test passed again (one passed, zero failed).

## Handoff command output

`git status --short` (the five research PDFs were already untracked before this task):

```text
 M .akr/akr.lock
 M .akr/records/raw-autotune/evidence.akr
 M .akr/records/raw-autotune/papercuts.akr
 M .akr/records/raw-autotune/work.akr
 M docs/generated/ACTIVE-WORK.md
 M docs/generated/CURRENT-STATE.md
 M docs/generated/DECISION-HISTORY.md
 M docs/generated/OPEN-QUESTIONS.md
 M docs/generated/PAPERCUTS.md
 M docs/generated/REVIEW-REQUIRED.md
 M docs/generated/ROADMAP.md
 M src/chroma.rs
 M src/luma.rs
 M src/memory.rs
?? docs/evidence/denoise-performance-20260906.md
?? examples/bench-chroma.rs
?? research/An-adaptive-Correction-Deep-Learning-based-Zero-Reference-Approach-for-Low-Light-Images.pdf
?? research/Illumination-estimation-for-nature-preserving-low-light-image-enhancement.pdf
?? research/original-pdfs-do-not-read-if-markdowns-present--saves-tokens/Rouf2012GDC.pdf
?? research/original-pdfs-do-not-read-if-markdowns-present--saves-tokens/mantiuk08datm.pdf
?? research/original-pdfs-do-not-read-if-markdowns-present--saves-tokens/marnerides2021.pdf
?? tests/support/
```

`akr build --check` reported all seven views and the lock current, with no
 diagnostics. Final `akr check --quiet` and `akr scratch prune` output:

```text
akr check — raw-autotune
  312 records, 414 revisions, 10 files
  commit (none), grammar 0.1, vocabulary 0.2, today 2026-09-06

  stage A  parse          414 revisions       ok
  stage B  type-check     414 revisions       ok
  stage C  link          406 references      ok
  stage D  resolve        312 heads           ok

  resolve detail
    heads                        250 live, 62 resolved by supersession chain
    supersession chains          79 (raw-autotune.assessment.scene-evidence-usefulness,
                                     raw-autotune.decision.vivid-is-a-sony-daylight-look-standard-is-the-hue-faithful-choice,
                                     raw-autotune.evidence.backlit-foliage-glow-is-exposure-20260810,
                                     raw-autotune.evidence.c5-acceptance-20260826,
                                     raw-autotune.evidence.compression-highlight-default-rollback-identity-20260810,
                                     raw-autotune.evidence.compression-highlight-paired-gate-20260810,
                                     raw-autotune.evidence.compression-highlight-regression-gate-20260810,
                                     raw-autotune.evidence.compression-highlight-sky-gate-20260810,
                                     raw-autotune.evidence.compression-ratio-batch-gate,
                                     raw-autotune.evidence.encoder-hints-real-frames,
                                     raw-autotune.evidence.encoder-hints-render-neutral,
                                     raw-autotune.evidence.exact-lens-profile-gate,
                                     raw-autotune.evidence.harmonic-default-output-identity-20260810,
                                     raw-autotune.evidence.harmonic-default-output-identity-committed-20260810,
                                     raw-autotune.evidence.harmonic-neutral-fallback-20260827,
                                     raw-autotune.evidence.highlight-fringe-origin-controls,
                                     raw-autotune.evidence.highlight-white-path-regression-gate,
                                     raw-autotune.evidence.highlight-white-path-target-grade,
                                     raw-autotune.evidence.night-day-ev100-separation-20260813,
                                     raw-autotune.evidence.night-day-tone-pixel-gate-20260813,
                                     raw-autotune.evidence.profile-experiment-regression-gate,
                                     raw-autotune.evidence.profile-memory-safety-gate,
                                     raw-autotune.evidence.residual-purple-sky-scope-review,
                                     raw-autotune.evidence.scene-corpus-rtx4060,
                                     raw-autotune.evidence.scene-policy-remains-observational,
                                     raw-autotune.evidence.scene-policy-report,
                                     raw-autotune.evidence.scene-rtx4060-pixel-identity-20260813,
                                     raw-autotune.evidence.scene-rtx4060-vulkan-20260813,
                                     raw-autotune.evidence.scene-visual-audit,
                                     raw-autotune.evidence.semantic-inference-is-observational-20260813,
                                     raw-autotune.evidence.semantic-pixel-identity-20260813,
                                     raw-autotune.evidence.semantic-sidecar-and-masks-20260813,
                                     raw-autotune.evidence.semantic-sky-camera-grade,
                                     raw-autotune.evidence.semantic-sky-chroma-ablation,
                                     raw-autotune.evidence.semantic-sky-chroma-camera-grade,
                                     raw-autotune.evidence.semantic-sky-feature-off,
                                     raw-autotune.evidence.semantic-sky-four-frame-ablation,
                                     raw-autotune.evidence.sky-corpus-dry-run-20260816,
                                     raw-autotune.evidence.sky-corpus-dry-run-20260816-r2,
                                     raw-autotune.evidence.sky-final-output-20260816,
                                     raw-autotune.evidence.sky-local-tone-hdr-20260816,
                                     raw-autotune.evidence.sky-local-tone-hdr-20260816-r2,
                                     raw-autotune.evidence.sky-output-determinism-20260816,
                                     raw-autotune.evidence.sky-output-determinism-20260816-r2,
                                     raw-autotune.evidence.sky-stage-attribution-20260816,
                                     raw-autotune.evidence.sky-stage-attribution-20260816-r2,
                                     raw-autotune.evidence.slice-5-dsc1289-archive-boundaries-20260816,
                                     raw-autotune.evidence.slice-5-release-corpus-memory-determinism-20260816,
                                     raw-autotune.observation.bundled-huesatmap-is-unpaired-uninterpolated-and-unchecked,
                                     raw-autotune.observation.remaining-work-blocked-on-user-captures,
                                     raw-autotune.observation.slice8-and-candidate-d-unblocked-20260828,
                                     raw-autotune.observation.spatial-highlight-false-colour-on-clipped-foliage,
                                     raw-autotune.papercut.state-only-revise-on-sealed-work-head-l002,
                                     raw-autotune.question.deleted-chroma-hull-clamp,
                                     raw-autotune.question.fully-clipped-core-threshold,
                                     raw-autotune.question.grid-valid-mean-confidence,
                                     raw-autotune.question.memory-planner-cannot-use-the-spatial-floor,
                                     raw-autotune.question.prediction-band-below-clip-ramp,
                                     raw-autotune.question.purple-sky-standing-after-slice-5,
                                     raw-autotune.question.spatial-highlight-floor-not-swept,
                                     raw-autotune.question.status-doc-standing-verification,
                                     raw-autotune.question.strength-compounding-is-unreachable,
                                     raw-autotune.question.unfitted-partial-cell-floor,
                                     raw-autotune.work.calibrated-hue-sat-table-candidate-d,
                                     raw-autotune.work.compression-aware-highlight-ratio-promotion,
                                     raw-autotune.work.guided-chroma-pass-fusion,
                                     raw-autotune.work.harmonic-highlight-experiment,
                                     raw-autotune.work.midtone-shadow-contrast-versus-reference-renderers,
                                     raw-autotune.work.night-low-light-rendering,
                                     raw-autotune.work.phase-4-backlit-scene-lighting-wiring,
                                     raw-autotune.work.raw-pyramid-highlight-baseline,
                                     raw-autotune.work.resolve-slice-5-open-questions,
                                     raw-autotune.work.rollback-compression-highlight-ratio-default,
                                     raw-autotune.work.scene-evidence-corpus-policy,
                                     raw-autotune.work.scene-model-pack,
                                     raw-autotune.work.semantic-sky-chromatic-ablation,
                                     raw-autotune.work.semantic-sky-highlight-ablation,
                                     raw-autotune.work.slice-8-local-tone-sky-ground-hdr-evaluation,
                                     raw-autotune.work.train-camsdd-scene-classifier)
    dispositions checked          0 unfinished children, 0 dispositioned
    topics                        2 on live records, no overlapping pair
    plan_of_record                0 live, 0 superseded
    acceptance                    150 checks, 103 satisfied
    sealed revisions             414 hashed, 414 match akr.lock
    contradictions                0 declared, 0 acknowledged

  build facts (not diagnostics):
    2 records stale, 0 at risk — see `akr review-queue`
    12 GB of scratch in 18 entries, 9 kept — nothing prunable

no diagnostics
nothing to prune: no unkept entry is 14 days old or more
```
