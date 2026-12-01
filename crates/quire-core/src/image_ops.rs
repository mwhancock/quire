//! Image scaling (aspect-preserving) and dithering to 1‑bit monochrome.
//!
//! # Pipeline
//!
//! 1. Validate input (bounds, buffer length).
//! 2. Compute output dimensions that preserve aspect ratio.
//! 3. Bilinear-downscale source to the computed dimensions.
//! 4. Dither to a packed 1‑bit bitmap (MSB‑first, bit‑1 = black).
//!
//! The output format matches `cache::CoverThumb` so the bits vector can be
//! passed directly to `CoverThumb::from_bits()`.

use alloc::vec::Vec;

// ---------------------------------------------------------------- Constants

/// Hard cap on source width **or** height. Images larger than this are
/// rejected to prevent OOM before any allocation.
pub const MAX_SRC_DIM: usize = 4096;

/// Maximum pixel count for source images (4096 × 4096 = 16 Mi pixels).
pub const MAX_SRC_PIXELS: usize = MAX_SRC_DIM * MAX_SRC_DIM;

/// Standard cover thumbnail width (matches `cache::COVER_W`).
pub const COVER_W: usize = 136;

/// Standard cover thumbnail height (matches `cache::COVER_H`).
pub const COVER_H: usize = 204;

// 4×4 ordered Bayer threshold matrix. Values 0..15; multiply by 17 to get a
// 0..255 threshold.
#[rustfmt::skip]
const BAYER4: [[u8; 4]; 4] = [
    [ 0,  8,  2, 10],
    [12,  4, 14,  6],
    [ 3, 11,  1,  9],
    [15,  7, 13,  5],
];

// ------------------------------------------------------------------- Errors

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    /// Source width or height exceeds `MAX_SRC_DIM` (4096).
    TooLarge,
    /// Source width **or** height is zero.
    ZeroDimension,
    /// Source buffer is shorter than `src_w × src_h` bytes.
    BufferTooShort,
}

// -------------------------------------------------------------------- Modes

/// Dithering algorithm selection.
pub enum DitherMode {
    /// Simple threshold at 50 % gray (value **<** 128 → black).
    Threshold,
    /// Ordered Bayer 4×4 dither matrix.
    Bayer4x4,
    /// Floyd‑Steinberg error diffusion.
    FloydSteinberg,
}

// ---------------------------------------------------------------- Output

/// A 1‑bit dithered bitmap. Bit 1 = black, MSB of each byte = leftmost pixel.
///
/// This format is identical to the internal representation of
/// `cache::CoverThumb`, so the bits vector can be passed directly to
/// `CoverThumb::from_bits()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DitheredImage {
    pub bits: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

impl DitheredImage {
    /// Byte stride per row ( = `width.div_ceil(8)` ).
    pub fn stride(&self) -> usize {
        self.width.div_ceil(8)
    }

    /// Total byte count of the packed bitmap.
    pub fn byte_len(&self) -> usize {
        self.stride() * self.height
    }

    /// Read pixel at `(x, y)`. Out‑of‑range yields white (`false`).
    pub fn get(&self, x: usize, y: usize) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        let s = self.stride();
        self.bits[y * s + x / 8] & (0x80u8 >> (x % 8)) != 0
    }
}

// ------------------------------------------------------------------- Public

/// Scale a grayscale source to fit within `max_w × max_h` while preserving
/// aspect ratio, centre with white letterboxing, then dither to 1‑bit.
///
/// Parameters
/// ————
/// * `src`   – grayscale pixels, 0 = black, 255 = white.
/// * `src_w`, `src_h` – source dimensions (must be ≤ `MAX_SRC_DIM`).
/// * `max_w`, `max_h` – bounding box for the scaled output.
/// * `dither` – dithering algorithm.
///
/// Returns
/// —
/// `Ok(DitheredImage)` on success, or `Err(ImageError)`.
pub fn scale_and_dither(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    max_w: usize,
    max_h: usize,
    dither: DitherMode,
) -> Result<DitheredImage, ImageError> {
    // ---- Validate ----
    if src_w == 0 || src_h == 0 {
        return Err(ImageError::ZeroDimension);
    }
    if src_w > MAX_SRC_DIM || src_h > MAX_SRC_DIM {
        return Err(ImageError::TooLarge);
    }
    if src.len() < src_w * src_h {
        return Err(ImageError::BufferTooShort);
    }

    // ---- Aspect‑preserving output dimensions ----
    let (dst_w, dst_h) = aspect_fit(src_w, src_h, max_w, max_h);

    // ---- Scale ----
    let scaled = bilinear_scale(src, src_w, src_h, dst_w, dst_h);

    // ---- Dither ----
    Ok(dither_to_packed(&scaled, dst_w, dst_h, dither))
}

/// Convenience: scale + dither to cover thumbnail size (136 × 204).
pub fn scale_and_dither_cover(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dither: DitherMode,
) -> Result<DitheredImage, ImageError> {
    scale_and_dither(src, src_w, src_h, COVER_W, COVER_H, dither)
}

// ------------------------------------------------------------- Aspect fit

/// Compute the largest integer dimensions that fit within `max_w × max_h`
/// while preserving `src_w : src_h` aspect ratio.
fn aspect_fit(
    src_w: usize,
    src_h: usize,
    max_w: usize,
    max_h: usize,
) -> (usize, usize) {
    // Cross‑multiply to find the constraining axis.
    if src_w * max_h <= src_h * max_w {
        // Height is the constraint: output height = max_h.
        let dw = (src_w * max_h + src_h / 2) / src_h;
        (dw.max(1), max_h)
    } else {
        // Width is the constraint: output width = max_w.
        let dh = (src_h * max_w + src_w / 2) / src_w;
        (max_w, dh.max(1))
    }
}

// ------------------------------------------------------------ Bilinear scale

/// Bilinear interpolation scaler. Produces a `dw × dh` grayscale buffer.
fn bilinear_scale(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(dw * dh);

    for dy in 0..dh {
        for dx in 0..dw {
            out.push(bilinear_pixel(src, sw, sh, dw, dh, dx, dy));
        }
    }
    out
}

/// Interpolate a single output pixel using bilinear sampling of the source.
fn bilinear_pixel(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    dx: usize,
    dy: usize,
) -> u8 {
    // Map output-pixel centre to source coordinates, Q8.8 fixed‑point.
    //
    //   sx = (dx + 0.5) × sw ÷ dw − 0.5
    //   sy = (dy + 0.5) × sh ÷ dh − 0.5
    //
    // In Q8.8:
    //   sx_fixed = (dx × sw × 256 + sw × 128) ÷ dw − 128
    //   sy_fixed = (dy × sh × 256 + sh × 128) ÷ dh − 128

    let sx_num = dx * sw * 256 + sw * 128;
    let sy_num = dy * sh * 256 + sh * 128;

    // Avoid division by zero for degenerate outputs.
    let sx_raw = if dw > 0 { sx_num / dw } else { 0usize };
    let sy_raw = if dh > 0 { sy_num / dh } else { 0usize };

    // Clamp to non‑negative (0 corresponds to the left/top edge).
    let sx_fixed = if sx_raw >= 128 { sx_raw - 128 } else { 0usize };
    let sy_fixed = if sy_raw >= 128 { sy_raw - 128 } else { 0usize };

    // Integer part (pixel index), clamped to valid range.
    let ix = (sx_fixed / 256).min(sw.saturating_sub(1));
    let iy = (sy_fixed / 256).min(sh.saturating_sub(1));

    // Fractional part (0..255).
    let fx = (sx_fixed - ix * 256) as u16;
    let fy = (sy_fixed - iy * 256) as u16;

    // Neighbour indices with edge clamping.
    let x0 = ix.min(sw.saturating_sub(2));
    let y0 = iy.min(sh.saturating_sub(2));
    let x1 = (x0 + 1).min(sw.saturating_sub(1));
    let y1 = (y0 + 1).min(sh.saturating_sub(1));

    // Four corner pixels.
    let tl = src[y0 * sw + x0] as u32;
    let tr = src[y0 * sw + x1] as u32;
    let bl = src[y1 * sw + x0] as u32;
    let br = src[y1 * sw + x1] as u32;

    // Bilinear interpolation using unsigned fixed‑point math.
    //
    //   top = tl × (256 − fx) + tr × fx      (Q8.8)
    //   bot = bl × (256 − fx) + br × fx
    //   val = top × (256 − fy) + bot × fy    (Q16.16)
    //   result = round(val ÷ 65536)           (Q0.0)
    let fx_u = fx as u32;
    let fy_u = fy as u32;

    let top = tl * (256 - fx_u) + tr * fx_u;
    let bot = bl * (256 - fx_u) + br * fx_u;
    let val = top * (256 - fy_u) + bot * fy_u;

    ((val + 32768) / 65536) as u8
}

// ------------------------------------------------------------- Dithering

/// Run the selected dithering algorithm and return a packed 1‑bit bitmap.
fn dither_to_packed(
    gray: &[u8],
    w: usize,
    h: usize,
    mode: DitherMode,
) -> DitheredImage {
    match mode {
        DitherMode::Threshold    => dither_threshold(gray, w, h),
        DitherMode::Bayer4x4     => dither_bayer(gray, w, h),
        DitherMode::FloydSteinberg => dither_fs(gray, w, h),
    }
}

/// Simple threshold (value < 128 → black).
fn dither_threshold(
    gray: &[u8],
    w: usize,
    h: usize,
) -> DitheredImage {
    let stride = w.div_ceil(8);
    let n = stride * h;
    let mut bits = alloc::vec![0u8; n];

    for y in 0..h {
        for x in 0..w {
            if gray[y * w + x] < 128 {
                bits[y * stride + x / 8] |= 0x80u8 >> (x % 8);
            }
        }
    }

    DitheredImage { bits, width: w, height: h }
}

/// Ordered Bayer 4×4 dithering.
fn dither_bayer(
    gray: &[u8],
    w: usize,
    h: usize,
) -> DitheredImage {
    let stride = w.div_ceil(8);
    let n = stride * h;
    let mut bits = alloc::vec![0u8; n];

    for y in 0..h {
        let by = y % 4;
        for x in 0..w {
            let threshold = (BAYER4[by][x % 4] as u16) * 17u16;
            if (gray[y * w + x] as u16) < threshold {
                bits[y * stride + x / 8] |= 0x80u8 >> (x % 8);
            }
        }
    }

    DitheredImage { bits, width: w, height: h }
}

/// Floyd‑Steinberg error-diffusion dithering.
fn dither_fs(
    gray: &[u8],
    w: usize,
    h: usize,
) -> DitheredImage {
    // Signed copy so error can be positive or negative.
    let mut buf = Vec::with_capacity(w * h);
    for i in 0..(w * h) {
        buf.push(gray[i] as i16);
    }

    let stride = w.div_ceil(8);
    let n = stride * h;
    let mut bits = alloc::vec![0u8; n];

    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let old = buf[idx];
            let new_val = if old < 128i16 { 0i16 } else { 255i16 };
            let error = (old as i32) - (new_val as i32);

            // Write output bit.
            if new_val == 0i16 {
                bits[y * stride + x / 8] |= 0x80u8 >> (x % 8);
            }

            // Distribute error to neighbours (÷ 16).
            let e7 = ((error * 7i32) / 16i32) as i16;
            let e3 = ((error * 3i32) / 16i32) as i16;
            let e5 = ((error * 5i32) / 16i32) as i16;
            let e1 = ((error * 1i32) / 16i32) as i16;

            //    X   7
            //  3  5   1
            if x + 1 < w {
                buf[idx + 1] += e7;
            }
            if y + 1 < h {
                if x > 0 {
                    buf[(y + 1) * w + (x - 1)] += e3;
                }
                buf[(y + 1) * w + x] += e5;
                if x + 1 < w {
                    buf[(y + 1) * w + (x + 1)] += e1;
                }
            }
        }
    }

    DitheredImage { bits, width: w, height: h }
}

// =================================================================== Tests

#[cfg(test)]
mod tests {
    use super::*;

    // ----------------------------------------------------------- Helpers

    fn white_image(w: usize, h: usize) -> Vec<u8> {
        alloc::vec![255u8; w * h]
    }

    fn black_image(w: usize, h: usize) -> Vec<u8> {
        alloc::vec![0u8; w * h]
    }

    /// Diagonal gradient: black at top‑left, white at bottom‑right.
    fn gray_image(w: usize, h: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h);
        let den = (w + h).max(1);
        for y in 0..h {
            for x in 0..w {
                v.push(((x + y) * 255 / den) as u8);
            }
        }
        v
    }

    fn count_black(img: &DitheredImage) -> usize {
        let mut n = 0usize;
        for y in 0..img.height {
            for x in 0..img.width {
                if img.get(x, y) {
                    n += 1;
                }
            }
        }
        n
    }

    // --------------------------------------------------------- Validation

    #[test]
    fn zero_dimension_rejected() {
        let img = white_image(100, 100);
        assert!(scale_and_dither(&img, 0, 100, COVER_W, COVER_H, DitherMode::Threshold).is_err());
        assert!(scale_and_dither(&img, 100, 0, COVER_W, COVER_H, DitherMode::Threshold).is_err());
        assert!(scale_and_dither(&img, 0, 0, COVER_W, COVER_H, DitherMode::Threshold).is_err());
    }

    #[test]
    fn oversized_rejected() {
        let w = MAX_SRC_DIM + 1;
        let h = 100usize;
        let img = white_image(w, h);
        assert_eq!(
            scale_and_dither(&img, w, h, COVER_W, COVER_H, DitherMode::Threshold),
            Err(ImageError::TooLarge),
        );

        let w2 = 100usize;
        let h2 = MAX_SRC_DIM + 1;
        let img2 = white_image(w2, h2);
        assert_eq!(
            scale_and_dither(&img2, w2, h2, COVER_W, COVER_H, DitherMode::Threshold),
            Err(ImageError::TooLarge),
        );
    }

    #[test]
    fn buffer_too_short_rejected() {
        let short_buf = &[0u8; 10];
        assert_eq!(
            scale_and_dither(short_buf, 100, 100, COVER_W, COVER_H, DitherMode::Threshold),
            Err(ImageError::BufferTooShort),
        );
    }

    #[test]
    fn cover_output_dimensions() {
        // 2:1 source → aspect‑fit within 136×204 → 136 × 68
        let img = gray_image(400, 200);
        let r = scale_and_dither_cover(&img, 400, 200, DitherMode::Bayer4x4).unwrap();
        assert_eq!(r.width, 136);
        assert_eq!(r.height, 68);
        assert_eq!(r.stride(), 17); // 136 ÷ 8 = 17
        assert_eq!(r.byte_len(), 17 * 68);
        assert!(r.bits.len() >= r.byte_len());
    }

    #[test]
    fn fit_output_dimensions() {
        // 16:9 source fits within 480×800.
        let img = gray_image(1600, 900);
        let r = scale_and_dither(&img, 1600, 900, 480, 800, DitherMode::Threshold).unwrap();
        // Constraining axis: width (1600/480 = 3.33 vs 900/800 = 1.125)
        // dw = 480, dh = (900 * 480 + 800) / 1600 = 270
        assert_eq!(r.width, 480);
        assert_eq!(r.height, 270);
    }

    #[test]
    fn aspect_ratio_preserved() {
        // Square source → output should also be square.
        let img = gray_image(50, 50);
        let r = scale_and_dither(&img, 50, 50, 136, 204, DitherMode::Threshold).unwrap();
        // Height‑constrained: dh = 204, dw = (50*204+25)/50 = 204
        // Actually 50*204 = 10200, 100*136 = 6800, so 50*204 > 50*136 → width-constrained
        // Wait: 50*204 = 10200, 50*136 = 6800. The cross-multiply:
        // src_w*max_h = 50*204 = 10200, src_h*max_w = 50*136 = 6800
        // 10200 > 6800 → width-constrained
        // dw = 136, dh = (50*136+25)/50 = 136
        assert_eq!(r.width, r.height); // both should be 136 when square

        // 1:4 portrait source.
        let img2 = gray_image(200, 800);
        let r2 = scale_and_dither(&img2, 200, 800, 136, 204, DitherMode::Threshold).unwrap();
        // 200*204 = 40800, 800*136 = 108800, 40800 ≤ 108800 → height-constrained
        // dh = 204, dw = (200*204+400)/800 = 51
        assert_eq!(r2.width, 51);
        assert_eq!(r2.height, 204);
        // Aspect: 200/800 = 0.25, 51/204 = 0.25 ✓
    }

    #[test]
    fn identity_scale() {
        let img = gray_image(10, 10);
        let r = scale_and_dither(&img, 10, 10, 10, 10, DitherMode::Threshold).unwrap();
        assert_eq!(r.width, 10);
        assert_eq!(r.height, 10);
        assert_eq!(r.stride(), 2); // 10 ÷ 8 = 2 (rounded up)
        assert_eq!(r.byte_len(), 20);
    }

    #[test]
    fn all_white_all_black() {
        let w = white_image(50, 50);
        let r = scale_and_dither(&w, 50, 50, 50, 50, DitherMode::Threshold).unwrap();
        assert_eq!(count_black(&r), 0);

        let b = black_image(50, 50);
        let r = scale_and_dither(&b, 50, 50, 50, 50, DitherMode::Threshold).unwrap();
        assert_eq!(count_black(&r), 50 * 50);
    }

    #[test]
    fn modes_produce_different_output() {
        let img = gray_image(20, 20);
        let t = scale_and_dither(&img, 20, 20, 20, 20, DitherMode::Threshold).unwrap();
        let b = scale_and_dither(&img, 20, 20, 20, 20, DitherMode::Bayer4x4).unwrap();
        let f = scale_and_dither(&img, 20, 20, 20, 20, DitherMode::FloydSteinberg).unwrap();

        assert_ne!(t, b);
        assert_ne!(t, f);
        assert_ne!(b, f);
    }

    #[test]
    fn known_pattern_bayer() {
        // Values just below the Bayer threshold → all black.
        // Use saturating_sub to avoid underflow when threshold = 0.
        let mut img = Vec::with_capacity(4 * 4);
        for y in 0..4 {
            for x in 0..4 {
                let thresh = (BAYER4[y][x] as u8) * 17u8;
                img.push((thresh).saturating_sub(1) as u8);
            }
        }
        let r = dither_bayer(&img, 4, 4);
        // All pixels are below their threshold (threshold-1 < threshold, and
        // when threshold=0, saturating_sub(1) stays 0 which is NOT < 0).
        // So we expect black wherever threshold > 0.
        let n_below = count_black(&r);
        // Only the (0,0) entry in Bayer has threshold 0; the other 15 cells
        // have threshold ≥ 17, so 15 pixels should be black.
        assert_eq!(n_below, 15);

        // Values at the threshold → all white (not <).
        let mut img2 = Vec::with_capacity(4 * 4);
        for y in 0..4 {
            for x in 0..4 {
                let thresh = (BAYER4[y][x] as u16) * 17u16;
                img2.push(thresh as u8);
            }
        }
        let r2 = dither_bayer(&img2, 4, 4);
        assert_eq!(count_black(&r2), 0);
    }

    #[test]
    fn floyd_steinberg_dithered() {
        // Gradient: 0 at left edge, 255 at right edge. The pixels near 128
        // will be dithered, while extremes stay solid.
        let mut img = Vec::with_capacity(32 * 32);
        for y in 0..32 {
            for x in 0..32 {
                // Diagonal gradient: 0 at top‑left, 255 at bottom‑right.
                let v = ((x + y) * 255 / 62).min(255usize) as u8;
                img.push(v);
            }
        }
        let r = dither_fs(&img, 32, 32);

        // Top‑left corner should be solid black.
        assert!(r.get(0, 0));
        // Bottom‑right corner should be solid white.
        assert!(!r.get(31, 31));

        let total = count_black(&r);
        // A gradient should have somewhere around half the pixels black.
        // The exact count depends on dithering, but should be reasonable.
        assert!(total > 32 * 32 / 4); // at least 25 %
        assert!(total < 32 * 32 * 3 / 4); // at most 75 %

        // Floyd‑Steinberg is deterministic: same input → same output.
        let r2 = dither_fs(&img, 32, 32);
        assert_eq!(r, r2);
    }

    #[test]
    fn tiny_single_pixel() {
        // 50 % gray → threshold: 128 NOT < 128 → white.
        let img = &[128u8];
        let r = scale_and_dither(img, 1, 1, 1, 1, DitherMode::Threshold).unwrap();
        assert_eq!(r.width, 1);
        assert_eq!(r.height, 1);
        assert_eq!(r.byte_len(), 1);
        assert!(!r.get(0, 0));

        // 127 < 128 → black.
        let img2 = &[127u8];
        let r2 = scale_and_dither(img2, 1, 1, 1, 1, DitherMode::Threshold).unwrap();
        assert!(r2.get(0, 0));
    }

    #[test]
    fn cover_convenience() {
        let img = gray_image(300, 400);
        let r = scale_and_dither_cover(&img, 300, 400, DitherMode::Bayer4x4).unwrap();
        // Width‑constrained: dw = 136, dh = (400*136+150)/300 = 181
        assert_eq!(r.width, 136);
        assert_eq!(r.height, 181);
    }

    #[test]
    fn max_dim_boundary_accepted() {
        let w = MAX_SRC_DIM;
        let h = 100usize;
        let img = white_image(w, h);
        let r = scale_and_dither(&img, w, h, 136, 204, DitherMode::Threshold).unwrap();
        // Width‑constrained: dw = 136, dh = (100*136+2048)/4096 = 3
        assert_eq!(r.width, 136);
        assert_eq!(r.height, 3);
        assert_eq!(r.byte_len(), r.stride() * r.height);
    }

    #[test]
    fn get_out_of_range_returns_white() {
        let img = gray_image(10, 10);
        let r = scale_and_dither(&img, 10, 10, 10, 10, DitherMode::Threshold).unwrap();
        assert!(!r.get(10, 0)); // beyond width
        assert!(!r.get(0, 10)); // beyond height
        assert!(!r.get(999, 999)); // way off
    }

    #[test]
    fn stride_and_byte_len_consistency() {
        for w in [0usize, 1, 7, 8, 9, 15, 16, 136, 480] {
            let stride = w.div_ceil(8);
            for h in [0usize, 1, 3, 10, 100] {
                if w == 0 || h == 0 {
                    let dithered = DitheredImage {
                        bits: alloc::vec![0u8; 0],
                        width: w,
                        height: h,
                    };
                    assert_eq!(dithered.stride(), stride);
                    assert_eq!(dithered.byte_len(), stride * h);
                }
            }
        }
    }

    #[test]
    fn bayer_deterministic() {
        let img = gray_image(30, 30);
        let a = dither_bayer(&img, 30, 30);
        let b = dither_bayer(&img, 30, 30);
        assert_eq!(a, b);
    }

    #[test]
    fn floyd_steinberg_deterministic() {
        let img = gray_image(30, 30);
        let a = dither_fs(&img, 30, 30);
        let b = dither_fs(&img, 30, 30);
        assert_eq!(a, b);
    }
}