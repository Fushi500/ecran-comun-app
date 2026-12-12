//! Picture metrics on 8-bit planes.

/// Mean SSIM of two planes of `width` x `height` (packed, `width` bytes per row), on 8x8
/// windows every 4 pixels (the window ffmpeg's `ssim` filter and x264 use), with the usual
/// constants (K1 = 0.01, K2 = 0.03, L = 255).
pub fn ssim(a: &[u8], b: &[u8], width: usize, height: usize) -> f64 {
    let (bw, bh) = (width / 4, height / 4);
    if bw < 2 || bh < 2 {
        return 1.0;
    }
    // Per 4x4 block: sum a, sum b, sum a^2 + b^2, sum ab.
    let mut blocks = vec![[0i64; 4]; bw * bh];
    for by in 0..bh {
        for bx in 0..bw {
            let mut s = [0i64; 4];
            for y in by * 4..by * 4 + 4 {
                for x in bx * 4..bx * 4 + 4 {
                    let (p, q) = (i64::from(a[y * width + x]), i64::from(b[y * width + x]));
                    s[0] += p;
                    s[1] += q;
                    s[2] += p * p + q * q;
                    s[3] += p * q;
                }
            }
            blocks[by * bw + bx] = s;
        }
    }
    let c1 = 0.01f64 * 0.01 * 255.0 * 255.0 * 64.0;
    let c2 = 0.03f64 * 0.03 * 255.0 * 255.0 * 64.0 * 63.0;
    let mut total = 0.0;
    for by in 0..bh - 1 {
        for bx in 0..bw - 1 {
            let mut s = [0i64; 4];
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let block = blocks[(by + dy) * bw + bx + dx];
                for k in 0..4 {
                    s[k] += block[k];
                }
            }
            let (s1, s2, ss, s12) = (s[0] as f64, s[1] as f64, s[2] as f64, s[3] as f64);
            let vars = ss * 64.0 - s1 * s1 - s2 * s2;
            let covar = s12 * 64.0 - s1 * s2;
            total += (2.0 * s1 * s2 + c1) * (2.0 * covar + c2) / ((s1 * s1 + s2 * s2 + c1) * (vars + c2));
        }
    }
    total / ((bw - 1) * (bh - 1)) as f64
}

/// Mean squared error of a full-resolution reference chroma plane (`width` x `height`,
/// packed) against a decoded half-resolution plane (`width / 2` per row) whose row 0 is
/// the reference's row 0, each decoded sample covering its 2x2 block.
pub fn chroma_mse(reference: &[u8], decoded: &[u8], width: usize, height: usize) -> f64 {
    let half = width / 2;
    let mut sum = 0u64;
    for y in 0..height {
        let d = &decoded[(y / 2) * half..(y / 2) * half + half];
        for (x, r) in reference[y * width..(y + 1) * width].iter().enumerate() {
            let e = i64::from(*r) - i64::from(d[x / 2]);
            sum += (e * e) as u64;
        }
    }
    sum as f64 / (width * height) as f64
}

pub fn psnr(mse: f64) -> f64 {
    if mse <= 0.0 { 99.0 } else { 10.0 * (255.0 * 255.0 / mse).log10() }
}

/// Variance of the 4-neighbour Laplacian over the inner pixels: how much fine detail
/// (edges) a picture has.
pub fn laplacian_variance(plane: &[u8], width: usize, height: usize) -> f64 {
    let (mut sum, mut sum2, mut n) = (0f64, 0f64, 0f64);
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let at = |dy: isize, dx: isize| {
                f64::from(plane[(y as isize + dy) as usize * width + (x as isize + dx) as usize])
            };
            let l = at(-1, 0) + at(1, 0) + at(0, -1) + at(0, 1) - 4.0 * at(0, 0);
            sum += l;
            sum2 += l * l;
            n += 1.0;
        }
    }
    let mean = sum / n;
    sum2 / n - mean * mean
}

/// Mean of `decoded - reference`.
pub fn bias(reference: &[u8], decoded: &[u8]) -> f64 {
    let sum: i64 = reference.iter().zip(decoded).map(|(r, d)| i64::from(*d) - i64::from(*r)).sum();
    sum as f64 / reference.len().max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn ssim_is_one_for_equal_planes_and_drops_with_noise() {
        let a = noise(64 * 64, 7);
        assert!((ssim(&a, &a, 64, 64) - 1.0).abs() < 1e-12);
        let blurred: Vec<u8> = a.iter().enumerate().map(|(i, v)| if i % 3 == 0 { 128 } else { *v }).collect();
        let s = ssim(&a, &blurred, 64, 64);
        assert!(s < 0.9 && s > 0.0, "{s}");
    }

    #[test]
    fn chroma_mse_compares_each_half_resolution_sample_with_its_block() {
        let reference = [10, 12, 0, 0, 10, 10, 0, 0];
        assert_eq!(chroma_mse(&reference, &[10, 0], 4, 2), 4.0 / 8.0);
        assert_eq!(psnr(0.0), 99.0);
        assert!((psnr(255.0 * 255.0 / 1000.0) - 30.0).abs() < 1e-9);
    }

    #[test]
    fn flat_planes_have_no_laplacian_and_edges_do() {
        assert_eq!(laplacian_variance(&[50; 100], 10, 10), 0.0);
        let stripes: Vec<u8> = (0..100).map(|i| if i % 2 == 0 { 0 } else { 255 }).collect();
        assert!(laplacian_variance(&stripes, 10, 10) > 1000.0);
    }
}
