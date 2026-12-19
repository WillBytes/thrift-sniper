use image::{imageops::FilterType, RgbImage};

pub const HIST_BINS: usize = 28;

pub fn extract_center_histogram(img: &RgbImage) -> Vec<f32> {
    let (w, h) = img.dimensions();
    let cw = ((w as f32 * 0.6).round() as u32).max(1);
    let ch = ((h as f32 * 0.6).round() as u32).max(1);
    let ox = (w - cw) / 2;
    let oy = (h - ch) / 2;

    let cropped = image::imageops::crop_imm(img, ox, oy, cw, ch).to_image();
    let small = image::imageops::resize(&cropped, 64, 64, FilterType::Triangle);

    let mut hist = vec![0.0f32; HIST_BINS];
    let total = (small.width() * small.height()) as f32;

    for px in small.pixels() {
        let r = px[0] as f32 / 255.0;
        let g = px[1] as f32 / 255.0;
        let b = px[2] as f32 / 255.0;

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

    if total > 0.0 {
        for x in &mut hist {
            *x /= total;
        }
    }
    hist
}

pub fn colour_similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| (x * y).sqrt()).sum()
}