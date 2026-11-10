//! Repeatable denoising timing and pixel/report fingerprints.
//! Run with `cargo run --profile debug-release --example bench-chroma -- 8 6000 4000 5`.
//! Append `luma` to measure the luminance filter instead. One warmup is excluded;
//! timing includes report serialization but excludes input cloning and hashing.
use raw_autotune::{chroma, types::LinearImage};
use sha2::{Digest, Sha256};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize, default| args.get(i).map_or(default, |v| v.parse::<usize>().unwrap());
    let (threads, width, height, repeats) = (arg(1, 1), arg(2, 1536), arg(3, 1024), arg(4, 5));
    let luma = args.get(5).is_some_and(|value| value == "luma");
    assert!(threads > 0 && width >= 2 && height >= 2 && repeats > 0);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .unwrap();
    let pixels = (0..width * height)
        .map(|i| {
            let value = (i as u32).wrapping_mul(747796405).wrapping_add(2891336453);
            let noise = ((value ^ (value >> 16)) & 65535) as f32 / 65535.0;
            let base = (i % width) as f32 / width as f32;
            [
                base + noise * 0.13,
                base * 0.7 + 0.01,
                base * 0.4 - noise * 0.09,
            ]
        })
        .collect();
    let original = LinearImage::new(width, height, pixels).unwrap();
    let mut times = Vec::new();
    for run in 0..=repeats {
        let mut image = original.clone();
        let start = Instant::now();
        let report = if luma {
            serde_json::to_string(&raw_autotune::luma::apply(&mut image, Some(1.0), 1.0).unwrap())
                .unwrap()
        } else {
            serde_json::to_string(&chroma::apply(&mut image, Some(1.0), 1.0).unwrap()).unwrap()
        };
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        if run > 0 {
            times.push(elapsed);
        }
        if run == repeats {
            let mut hash = Sha256::new();
            for pixel in &image.pixels {
                for channel in pixel {
                    hash.update(channel.to_bits().to_le_bytes());
                }
            }
            println!(
                "luma={luma} threads={threads} size={width}x{height} sha256={:x} report={report}",
                hash.finalize()
            );
        }
    }
    times.sort_by(f64::total_cmp);
    println!(
        "median_ms={:.3} samples_ms={times:?}",
        times[times.len() / 2]
    );
}
