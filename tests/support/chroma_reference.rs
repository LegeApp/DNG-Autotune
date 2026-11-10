// Frozen pre-optimization reference from 8c6370b5 for bitwise regression checks.
use super::*;

fn downsample(
    plane: &[f32],
    width: usize,
    height: usize,
    factor: usize,
) -> (Vec<f32>, usize, usize) {
    let small_width = width / factor;
    let small_height = height / factor;
    let mut small = vec![0.0f32; small_width * small_height];
    small
        .par_chunks_exact_mut(small_width.max(1))
        .enumerate()
        .for_each(|(y, row)| {
            for (x, out) in row.iter_mut().enumerate() {
                let mut sum = 0.0f32;
                for dy in 0..factor {
                    for dx in 0..factor {
                        sum += plane[(y * factor + dy) * width + (x * factor + dx)];
                    }
                }
                *out = sum / (factor * factor) as f32;
            }
        });
    (small, small_width, small_height)
}

/// Bilinear sample of a low-resolution plane at a full-resolution pixel centre.
#[inline]
fn sample_bilinear(
    plane: &[f32],
    small_width: usize,
    small_height: usize,
    x: usize,
    y: usize,
    factor: usize,
) -> f32 {
    // Centre of the full-res pixel expressed in low-res coordinates.
    let fx = ((x as f32 + 0.5) / factor as f32 - 0.5).clamp(0.0, (small_width - 1) as f32);
    let fy = ((y as f32 + 0.5) / factor as f32 - 0.5).clamp(0.0, (small_height - 1) as f32);
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(small_width - 1);
    let y1 = (y0 + 1).min(small_height - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let top = plane[y0 * small_width + x0] * (1.0 - tx) + plane[y0 * small_width + x1] * tx;
    let bottom = plane[y1 * small_width + x0] * (1.0 - tx) + plane[y1 * small_width + x1] * tx;
    top * (1.0 - ty) + bottom * ty
}

pub(super) fn guided_chroma(
    chroma: &[[f32; 3]],
    luma: &[f32],
    output: &mut [[f32; 3]],
    width: usize,
    height: usize,
    radius: usize,
    epsilon: f32,
) {
    let factor = GUIDED_SUBSAMPLE;
    if width / factor < 2 || height / factor < 2 {
        output.copy_from_slice(chroma);
        return;
    }

    let guide: Vec<f32> = luma.iter().map(|y| guide_value(*y)).collect();
    let (small_guide, small_width, small_height) = downsample(&guide, width, height, factor);
    let small_radius = (radius / factor).max(1);

    let mean_guide = box_blur_plane(&small_guide, small_width, small_height, small_radius);
    let guide_squared: Vec<f32> = small_guide.iter().map(|g| g * g).collect();
    let mean_guide_squared =
        box_blur_plane(&guide_squared, small_width, small_height, small_radius);
    let variance: Vec<f32> = mean_guide_squared
        .iter()
        .zip(&mean_guide)
        .map(|(squared, mean)| (squared - mean * mean).max(0.0))
        .collect();

    for channel in 0..3 {
        let plane: Vec<f32> = chroma.iter().map(|c| c[channel]).collect();
        let (small_plane, _, _) = downsample(&plane, width, height, factor);
        let mean_plane = box_blur_plane(&small_plane, small_width, small_height, small_radius);
        let cross: Vec<f32> = small_guide
            .iter()
            .zip(&small_plane)
            .map(|(g, p)| g * p)
            .collect();
        let mean_cross = box_blur_plane(&cross, small_width, small_height, small_radius);

        let slope: Vec<f32> = mean_cross
            .iter()
            .zip(&mean_guide)
            .zip(&mean_plane)
            .zip(&variance)
            .map(|(((cross, guide_mean), plane_mean), var)| {
                (cross - guide_mean * plane_mean) / (var + epsilon)
            })
            .collect();
        let intercept: Vec<f32> = mean_plane
            .iter()
            .zip(&slope)
            .zip(&mean_guide)
            .map(|((plane_mean, a), guide_mean)| plane_mean - a * guide_mean)
            .collect();

        let mean_slope = box_blur_plane(&slope, small_width, small_height, small_radius);
        let mean_intercept = box_blur_plane(&intercept, small_width, small_height, small_radius);

        output
            .par_chunks_exact_mut(width)
            .enumerate()
            .for_each(|(y, row)| {
                for (x, out) in row.iter_mut().enumerate() {
                    let a = sample_bilinear(&mean_slope, small_width, small_height, x, y, factor);
                    let b =
                        sample_bilinear(&mean_intercept, small_width, small_height, x, y, factor);
                    out[channel] = a * guide[y * width + x] + b;
                }
            });
    }

    // The three channels were fitted independently, so the result no longer has
    // exactly zero luminance the way the input did. Projecting it back costs one
    // subtraction and restores the guarantee this whole module rests on.
    output.par_iter_mut().for_each(|c| {
        let residual = luminance(*c);
        c[0] -= residual;
        c[1] -= residual;
        c[2] -= residual;
    });
}
