// Frozen pre-optimization application/report loop from 8c6370b5.
use super::*;
fn guided_ev(ev: &[f32], width: usize, height: usize, radius: usize) -> (Vec<f32>, f32) {
    let mean = box_blur_plane(ev, width, height, radius);
    let squared: Vec<f32> = ev.par_iter().map(|v| v * v).collect();
    let mean_squared = box_blur_plane(&squared, width, height, radius);

    let variance: Vec<f32> = mean_squared
        .par_iter()
        .zip(&mean)
        .map(|(mean_sq, mean)| (mean_sq - mean * mean).max(0.0))
        .collect();

    // Calibrate the regularisation to the noise the frame actually shows: the
    // low percentile of the local variance is the flat-region grain, and a real
    // edge sits far above it.
    let noise_variance = sampled_percentile(&variance, NOISE_FLOOR_PERCENTILE);
    let epsilon = (NOISE_EPS_MULTIPLE * noise_variance).max(MIN_EPS);

    let slope: Vec<f32> = variance
        .par_iter()
        .map(|variance| variance / (variance + epsilon))
        .collect();
    let intercept: Vec<f32> = slope
        .par_iter()
        .zip(&mean)
        .map(|(a, mean)| (1.0 - a) * mean)
        .collect();

    let mean_slope = box_blur_plane(&slope, width, height, radius);
    let mean_intercept = box_blur_plane(&intercept, width, height, radius);

    let smoothed = mean_slope
        .par_iter()
        .zip(&mean_intercept)
        .zip(ev)
        .map(|((a, b), value)| a * value + b)
        .collect();
    (smoothed, epsilon)
}

pub fn apply(
    image: &mut LinearImage,
    snr10_ev: Option<f32>,
    scale: f32,
) -> Option<LumaDenoiseReport> {
    let snr10_ev = snr10_ev.filter(|value| value.is_finite())?;
    let strength = (automatic_strength(snr10_ev) * scale).clamp(0.0, 1.0);
    if strength <= 0.0 {
        return None;
    }
    let (width, height) = (image.width, image.height);
    if width < 2 || height < 2 {
        return None;
    }
    let blend = strength * MAX_BLEND;

    // Luminance of each pixel, and its EV relative to middle grey. A pixel whose
    // luminance is non-positive (pure black, or an out-of-gamut negative) carries
    // no signal to denoise, so it is pinned to the darkest EV and its correction
    // is forced to zero below.
    let luma: Vec<f32> = image.pixels.par_iter().map(|p| luminance(*p)).collect();
    let ev: Vec<f32> = luma
        .par_iter()
        .map(|y| (y.max(LUMA_FLOOR) / MID_GRAY).log2())
        .collect();

    let (smoothed, epsilon) = guided_ev(&ev, width, height, RADIUS);

    // Apply the luminance change as a single additive delta to all three
    // channels, which preserves `rgb - Y` — the colour — exactly.
    let mean_abs_correction_ev = std::sync::atomic::AtomicU64::new(0);
    let counted = std::sync::atomic::AtomicU64::new(0);
    image
        .pixels
        .par_iter_mut()
        .zip(luma.par_iter())
        .zip(ev.par_iter())
        .zip(smoothed.par_iter())
        .for_each(|(((pixel, y), ev), smoothed)| {
            if *y <= LUMA_FLOOR || !y.is_finite() {
                return;
            }
            let target_ev = ev + blend * (smoothed - ev);
            let new_y = MID_GRAY * target_ev.exp2();
            if !new_y.is_finite() {
                return;
            }
            let delta = new_y - *y;
            pixel[0] += delta;
            pixel[1] += delta;
            pixel[2] += delta;
            mean_abs_correction_ev.fetch_add(
                ((target_ev - ev).abs() * 1.0e6) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });

    let counted = counted.load(std::sync::atomic::Ordering::Relaxed).max(1);
    let mean_abs_correction_ev =
        (mean_abs_correction_ev.load(std::sync::atomic::Ordering::Relaxed) as f32 / 1.0e6)
            / counted as f32;

    Some(LumaDenoiseReport {
        strength,
        radius: RADIUS,
        epsilon,
        snr10_ev,
        mean_abs_correction_ev,
    })
}
