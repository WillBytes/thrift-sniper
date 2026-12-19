use image::{imageops::FilterType, DynamicImage, RgbImage};

/// 64-bit dHash on a 9x8 grayscale grid.
pub fn dhash(img: &RgbImage) -> u64 {
    let gray = DynamicImage::ImageRgb8(img.clone())
        .grayscale()
        .resize_exact(9, 8, FilterType::Triangle)
        .to_luma8();

    let mut hash = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            let left = gray.get_pixel(x, y)[0];
            let right = gray.get_pixel(x + 1, y)[0];
            if left > right {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    hash
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}