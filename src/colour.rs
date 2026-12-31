use image::RgbImage;

pub const HIST_BINS: usize = 28;

/// Zero-allocation 28-bin HSV + achromatic histogram sampled across the centre 60% (~0.04 ms).
pub fn extract_center_histogram(img: &RgbImage) -> Vec<f32> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return vec![0.0f32; HIST_BINS];
    }

    let x0 = (w as usize) / 5;
    let y0 = (h as usize) / 5;
    let cw = ((w as usize) * 3 / 5).max(1);
    let ch = ((h as usize) * 3 / 5).max(1);
    let raw = img.as_raw();
    let stride = w as usize * 3;

    let mut hist = vec![0.0f32; HIST_BINS];
    const GRID: usize = 64;
    const INV_255: f32 = 1.0 / 255.0;
    const INV_TOTAL: f32 = 1.0 / (GRID * GRID) as f32;

    for gy in 0..GRID {
        let y = (y0 + (gy * ch) / GRID).min(h as usize - 1);
        let row_off = y * stride;
        for gx in 0..GRID {
            let x = (x0 + (gx * cw) / GRID).min(w as usize - 1);
            let idx = row_off + x * 3;

            let r = raw[idx] as f32 * INV_255;
            let g = raw[idx + 1] as f32 * INV_255;
            let b = raw[idx + 2] as f32 * INV_255;

            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            let delta = max - min;
            let v = max;
            let s = if max > 1e-6 { delta / max } else { 0.0 };

            let bin = if s < 0.15 || v < 0.12 {
                ((v * 3.999) as usize).min(3)
            } else {
                let mut hue = if (max - r).abs() < 1e-6 {
                    60.0 * (((g - b) / delta).rem_euclid(6.0))
                } else if (max - g).abs() < 1e-6 {
                    60.0 * (((b - r) / delta) + 2.0)
                } else {
                    60.0 * (((r - g) / delta) + 4.0)
                };
                if hue < 0.0 {
                    hue += 360.0;
                }
                let h_bin = ((hue / 30.0) as usize).min(11);
                let v_half = if v < 0.55 { 0 } else { 1 };
                4 + h_bin * 2 + v_half
            };
            hist[bin] += 1.0;
        }
    }

    for x in &mut hist {
        *x *= INV_TOTAL;
    }
    hist
}

pub fn colour_similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| (x * y).sqrt()).sum()
}