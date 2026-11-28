# JPXL versus BPG for OpenArc archive sizing

Date: 2026-09-18

Implementation status: the follow-up change adopted SSIMULACRA2 50 as
OpenArc's default and fixed interactive target. Non-interactive quality,
search effort, and lossless mode remain separately selectable.

## Conclusion

OpenArc should retune JPXL before restoring BPG. The current output-size regression is explained primarily by OpenArc's policy: `best` asks JPXL for SSIMULACRA2 90, above JPXL Balanced's own default of 85 and far above the quality represented by OpenArc's former BPG QP 29 output. The current JPXL controller is adapting rate to content and meeting the requested score; there is no evidence here that scheduler failure accounts for the roughly 7.4x size gap between the current q90 output and the historical BPG-equivalent output on the inspected RAW.

A same-render measurement is decisive enough to reject immediate BPG restoration: on one 5712x4284 frame JPXL q50 was 178,980 bytes versus BPG QP 29 at 191,889 bytes, while JPXL scored 52.689 SSIMULACRA2 / 39.808 dB PSNR versus BPG's -3.444 / 36.457 dB. On a harder 8160x6120 frame JPXL q50 was 776,409 bytes versus BPG's 916,167, although BPG scored higher there (58.866 versus 50.167). JPXL q60 brackets that BPG quality point at 1,009,925 bytes. This is a target-selection tradeoff within the desired size range, not evidence that JPXL cannot reach it.

## What the old BPG default actually was

Immediately before commit `40fc7a0f0484791b76e003c76fb02113b76e347c` removed BPG encoding, OpenArc's `best` preset meant:

- QP 29 (`Fast` was QP 32);
- bpg-rs `Effort::Slow`, represented by encoder type 1 and compression level 8;
- AQ off by default;
- YCbCr BT.709, full range;
- 4:2:0 for ordinary photographic input;
- 12-bit output for developed RAW input.

Sources: `git show 40fc7a0f^:src/bpg_wrapper.rs`, specifically `BpgEffort::default_quality`, `compression_level`, `encoder_type`, `BpgAq::default`, `BpgConfig::to_encoder_config`, and the RAW branch of `encode_image_to_bpg`; the removal commit itself is `40fc7a0f`. Current bpg-rs corroborates the preset semantics: `crates/still265/src/lib.rs` at bpg-rs `ac004c44a17e1492e334428f45cb0083ea670b35` defines Slow as the default archival effort and AQ Off as the default. Its current CLI defaults are not identical to old OpenArc—`crates/bpg-tools/src/main.rs` now defaults to QP 28, 8-bit, Slow, AQ Off, and auto-4:2:0 for YCbCr—so current bare `bpg-tools encode` must not be mistaken for the retired OpenArc preset.

This matters to the comparison. Old BPG saved bytes partly by discarding three quarters of the chroma samples through 4:2:0 and by accepting the quality of a fixed QP 29. JPXL's VarDCT path does not expose chroma subsampling and OpenArc carries the developed source precision. Restoring BPG would therefore restore a different fidelity contract, not merely a different entropy coder.

## Current OpenArc JPXL policy

At OpenArc HEAD `222944f6e431e0c941f6d46b97afbccaa08327d7`:

- `JxlEffort::Best` targets SSIMULACRA2 90 with JPXL Balanced effort.
- `JxlEffort::Fast` targets 82 with JPXL Fast effort.
- JPXL itself defaults to 85 for Balanced and 70 for Fast.
- OpenArc first requests a hard score floor. If the bounded search cannot meet it, OpenArc logs the miss and explicitly reruns with JPXL's `BestEffort` fallback rather than dropping the image.

Sources: `crates/codecs/jxl.rs:99-139`, `crates/codecs/jxl.rs:391-452`, and `src/jxl_wrapper.rs:29-45`; JPXL `crates/jpxl/src/lib.rs` at `1e2004aa0672259279cc24a52d4b8e264f675b77`, especially `Effort::default_score`, `Encoder::with_ssimulacra2_score`, and `Encoder::perceptual_encode`.

The important mismatch is therefore in OpenArc's preset, not an accidental use of JPXL's fixed-rate mode. Commit `40fc7a0f` initially replaced BPG with fixed 2.5 bpp `best` / 1.5 bpp `fast`. Commit `9632ea6bab1f20c88e2170485f4ba2c8e5413f81` moved to perceptual targets, and `222944f6` removed the remaining public fixed-rate paths. The current code does invoke the perceptual controller; it just asks it for an expensive point on the curve.

## Does the scheduler adapt correctly?

Yes, within the evidence inspected.

JPXL's controller scores reconstructed full-frame pixels at every canonical probe, navigates a shared quantizer ladder, then exact-prices the smallest retained finalist meeting the floor. Balanced is bounded at five navigation probes (plus one possible rescue), three exact prices, and two fresh structural builds; Fast uses three, two, and two. The public facade refuses an under-target result unless a caller explicitly chooses a fallback. Sources: JPXL `crates/jpxl-encode-policy/src/quality.rs` at `1e2004aa`, especially the module contract, `QualityBudget::for_preset`, `search_frame_perceptual`, and `search_frame_perceptual_with_budget`; `crates/jpxl/src/lib.rs` for fallback handling.

The retained 13-image exact quality/rate closure also shows that score scheduling is not creating a large intrinsic byte penalty. On 91 Balanced target cells it reported zero controller-floor violations, zero budget overages, and a 0.99281 geometric-mean byte ratio against matched-score fixed-rate JPXL (about 0.7% smaller, not larger). Fast reported 0.98184. Source: `/mnt/Samsung980_1TB/Rust-projects/jpegXL-rs/.agent/scratch/quality-rate-curve-xlarge-exact-20260823/README.md` and `report-{balanced,fast}-13of13-exact.md` (artifact commit `628b6c7b24577e61b4e06c1d6fea428e1a155541`; report SHA-256 `8faf33ba...` and `120905d3...`). Those artifacts predate the current predictor, so they establish the controller design rather than every current byte.

The current local probe is consistent with that design. On the 5712x4284 developed 16-bit render, achieved score and bytes rose monotonically with the requested score:

| request | bytes | bpp | achieved SSIMULACRA2 | PSNR dB |
|---:|---:|---:|---:|---:|
| 50 | 178,980 | 0.0585 | 52.689 | 39.808 |
| 60 | 230,305 | 0.0753 | 60.967 | 40.976 |
| 70 | 319,334 | 0.1044 | 71.295 | 42.796 |
| 75 | 383,935 | 0.1255 | 75.902 | 43.652 |
| 80 | 505,464 | 0.1653 | 80.950 | 44.805 |
| 82 | 587,151 | 0.1920 | 82.766 | 45.322 |
| 85 | 768,720 | 0.2513 | 85.629 | 46.168 |
| 90 | 1,420,689 | 0.4645 | 90.576 | 48.110 |

Primary artifacts: `/tmp/tmp.eotQVi5gms/render/20260915_132549_auto.ppm`, `/tmp/tmp.eotQVi5gms/compare/jpxl-results.tsv`, and the corresponding `.jxl`/decoded PPM files. Scores were independently re-read with JPXL's checked-in `jpxl compare` command. The source PPM SHA-256 is `8cf6d47f...`; the TSV SHA-256 is `2163315f...`. The probe used `src/bin/jpxl_score_probe.rs`, which calls the same `codecs::jxl::encode` path as OpenArc.

Content adaptation is also visible at the same requested scores. An 8160x6120 developed 16-bit render used 0.1244 bpp at q50, 0.2237 at q70, and 0.3776 at q80, versus 0.0585, 0.1044, and 0.1653 bpp on the inspected 5712x4284 render. Sources: `/tmp/tmp.eotQVi5gms/high-complexity/render/20260917_184152_auto.png` and its `jpxl-q{50,60,70,80,90}.jxl` outputs. The scheduler is not forcing same-dimension images to a fixed size; it is spending substantially more bits per pixel on the harder frame.

The strongest sizing check is the exact OpenArc API q50 run over all 12 supplied RAWs: total 4,674,604 bytes, average 389,550, minimum 178,980, maximum 776,409. The corresponding q90 corpus was about 28 MB. This was run through `jpxl_score_probe`/`codecs::jxl::encode`, not a separate CLI-only path. It demonstrates that simply changing the score target restores the sub-megabyte archive range across the supplied corpus without a scheduler change.

## Direct JPXL/BPG evidence

The same 5712x4284 developed render was encoded with the retired OpenArc-equivalent BPG settings (`--qp 29 --bit-depth 12 --format 420 --effort slow --aq off --color-space bt709`) and compared in the same decoded PPM domain:

| codec/setting | bytes | bpp | SSIMULACRA2 | PSNR dB |
|---|---:|---:|---:|---:|
| BPG QP 29 | 191,889 | 0.0627 | -3.444 | 36.457 |
| JPXL q50 | 178,980 | 0.0585 | 52.689 | 39.808 |
| JPXL q70 | 319,334 | 0.1044 | 71.295 | 42.796 |
| JPXL q80 | 505,464 | 0.1653 | 80.950 | 44.805 |
| JPXL q90 (current `best`) | 1,420,689 | 0.4645 | 90.576 | 48.110 |

Primary artifacts: `/tmp/tmp.eotQVi5gms/compare/bpg-results.tsv` (SHA-256 `2f7be49b...`), `/tmp/tmp.eotQVi5gms/compare/jpxl-results.tsv`, `bpg-qp29.bpg`, and their decoded PPMs. JPXL q50 is 6.7% smaller than BPG QP 29 while gaining 3.35 dB PSNR and about 56 SSIMULACRA2 points. The current q90 default is 7.40x BPG's size because it buys a much higher measured quality level.

This is a same-size comparison, not a complete matched-quality curve: BPG QP 29 falls below the lowest sampled JPXL score. It therefore supports “JPXL can occupy BPG's size range with better quality,” but it does not quantify the lowest JPXL target that remains acceptable across a diverse archive.

The harder 8160x6120 / 50 MP frame supplies the opposite side of that uncertainty:

| codec/setting | bytes | bpp | SSIMULACRA2 | PSNR dB |
|---|---:|---:|---:|---:|
| BPG QP 29 | 916,167 | 0.1468 | 58.866 | 39.256 |
| JPXL q50 | 776,409 | 0.1244 | 50.167 | 37.263 |
| JPXL q60 | 1,009,925 | 0.1618 | approximately 60 floor | not remeasured |
| JPXL q90 | 5,283,835 | 0.8464 | approximately 90 floor | not remeasured |

These local commands used the same developed render and the historical BPG-equivalent settings. They show that q50 is smaller but not always equal-quality; q60 brackets BPG's achieved score and size. A corpus-level matched-score interpolation is still needed, but the useful operating range is clearly around q50-q60, not q90.

No retained tri-codec JPXL/BPG/JPEG2000 heads-up report was found in the scoped repositories or the wider `Rust-projects` filename search. `bpg-rs/scripts/headsup_quality.py` compares still265 with BPG-C/x265; `JPXL/tools/codec_compare.py` compares JPXL with libjxl. Neither is the remembered three-codec benchmark. The current same-render artifacts above are consequently the available direct evidence.

## Recommendation

1. Do not restore BPG now. JPXL has already demonstrated BPG-range bytes at substantially better measured quality on the inspected RAW.
2. Retune OpenArc's public presets before changing the scheduler. For the stated BPG-like archive-density goal, the evidence-backed starting pair is `best = 60` and `fast = 50`: q50 already yields 179-776 KiB across all 12 supplied RAWs, while q60 brackets the former BPG quality/size point on the hardest measured 50 MP frame. If strict minimum size is the priority, make q50 the explicit default archive-density policy; q80 is a reasonable higher-quality opt-in (505 KiB on the easy inspected frame), but it is not the closest analogue to old BPG.
3. Gate the final numbers on a small locked archive corpus using the exact former BPG settings and JPXL targets 50/60/70/75/80. Compare per-image bytes and decoded SSIMULACRA2/PSNR, and include difficult 50 MP frames. The scheduler should only become the next tuning target if JPXL remains materially larger at the *same achieved quality*; the retained matched-score JPXL evidence suggests any controller overhead is percentage-scale, not the multi-fold gap seen at score 90.

## Uncertainties

- JPXL q50 sizing covers all 12 supplied RAWs, but direct decoded BPG/JPXL quality comparisons cover only two developed RAWs; the full corpus is not yet a matched-quality codec comparison.
- The old tri-codec benchmark artifacts were not found, so their remembered conclusion cannot be audited here.
- BPG's sampled QP curve is not fully monotone at the poorer QPs, which may reflect still265 behavior or colour/chroma conversion sensitivity. The QP 29 point is the historical default and is the only one used for the recommendation.
- The JPXL 13-image closure was produced at an older JPXL revision with a documented dirty tree. Current source has since promoted predictor/navigation changes, although the current same-render probe independently shows correct floor tracking and content-sensitive rate.
