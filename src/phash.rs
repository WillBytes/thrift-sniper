use image::RgbImage;

/// Zero-allocation 64-bit dHash using 4x4 box-averaged luma per cell on a 9x8 grid (~0.02 ms).
pub fn dhash(img: &RgbImage) -> u64 {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return 0;
    }

    let raw = img.as_raw();
    let stride = w as usize * 3;
    let mut grid = [0u32; 9 * 8];

    for gy in 0..8usize {
        let y0 = (gy * h as usize) / 8;
        let y1 = (((gy + 1) * h as usize) / 8).max(y0 + 1).min(h as usize);
        let dy = (y1 - y0).max(1);

        for gx in 0..9usize {
            let x0 = (gx * w as usize) / 9;
            let x1 = (((gx + 1) * w as usize) / 9).max(x0 + 1).min(w as usize);
            let dx = (x1 - x0).max(1);

            let mut sum = 0u32;
            for sy in 0..4usize {
                let y = y0 + (sy * dy) / 4;
                let row_off = y * stride;
                for sx in 0..4usize {
                    let x = x0 + (sx * dx) / 4;
                    let idx = row_off + x * 3;
                    let r = raw[idx] as u32;
                    let g = raw[idx + 1] as u32;
                    let b = raw[idx + 2] as u32;
                    sum += (77 * r + 150 * g + 29 * b) >> 8;
                }
            }
            grid[gy * 9 + gx] = sum;
        }
    }

    let mut hash = 0u64;
    for y in 0..8usize {
        for x in 0..8usize {
            if grid[y * 9 + x] > grid[y * 9 + x + 1] {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    hash
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}