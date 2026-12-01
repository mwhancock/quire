//! Drawing JPEG pictures in bounded memory.
//!
//! The image is decoded a block at a time, shrunk and dithered row by row, and
//! handed to the caller pixel by pixel. Peak memory depends on the image
//! width (one 16-row band), never on its area.

use alloc::vec;
use alloc::vec::Vec;

use tjpgd_rs::{JpegDecoder, PixelFormat, Rect, Scale};

use crate::epub::ByteRead;

/// TJpgDec's working area for baseline images.
const WORKSPACE: usize = 3500;
/// Tallest block row the decoder emits.
const BAND_ROWS: usize = 16;
/// Widest image drawn after decoder pre-scaling.
const MAX_BAND_WIDTH: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureError {
    /// Not a baseline JPEG, or damaged.
    Unsupported,
    TooLarge,
}

/// Largest size with the image's aspect ratio inside the box. Never enlarges.
pub fn fit(w: u16, h: u16, box_w: u16, box_h: u16) -> (u16, u16) {
    let (w, h) = (u32::from(w.max(1)), u32::from(h.max(1)));
    let (bw, bh) = (u32::from(box_w), u32::from(box_h));
    let (mut sw, mut sh) = (w, h);
    if sw > bw {
        (sw, sh) = (bw, h * bw / w);
    }
    if sh > bh {
        (sw, sh) = (w * bh / h, bh);
    }
    (sw.max(1) as u16, sh.max(1) as u16)
}

/// Only JPEG is supported. Checked by name so other entries are never opened:
/// reading a compressed one would allocate a decompressor for nothing.
pub fn is_jpeg_name(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("");
    ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")
}

/// Buffers a [`ByteRead`]: the decoder reads some headers byte by byte.
struct Buffered<R> {
    inner: R,
    buf: [u8; 512],
    at: usize,
    len: usize,
}

impl<R: ByteRead> Buffered<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: [0; 512],
            at: 0,
            len: 0,
        }
    }

    fn pull(&mut self, out: &mut [u8]) -> Option<usize> {
        if self.at == self.len {
            self.len = self.inner.read(&mut self.buf).ok()?;
            self.at = 0;
        }
        let n = out.len().min(self.len - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Some(n)
    }

    fn byte(&mut self) -> Option<u8> {
        let mut b = [0];
        (self.pull(&mut b)? == 1).then_some(b[0])
    }

    fn word(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes([self.byte()?, self.byte()?]))
    }
}

impl<R: ByteRead> embedded_io::ErrorType for Buffered<R> {
    type Error = embedded_io::ErrorKind;
}

impl<R: ByteRead> embedded_io::Read for Buffered<R> {
    fn read(&mut self, out: &mut [u8]) -> Result<usize, Self::Error> {
        self.pull(out).ok_or(embedded_io::ErrorKind::Other)
    }
}

/// Pixel size from a JPEG's frame header, without decoding. `None` if the data
/// is not a JPEG.
pub fn jpeg_size<R: ByteRead>(reader: R) -> Option<(u16, u16)> {
    let mut r = Buffered::new(reader);
    if r.word()? != 0xFFD8 {
        return None;
    }
    loop {
        if r.byte()? != 0xFF {
            return None;
        }
        let mut marker = r.byte()?;
        while marker == 0xFF {
            marker = r.byte()?;
        }
        let len = r.word()?.checked_sub(2)?;
        // Frame headers: C0..CF except the table markers C4, C8 and CC.
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            r.byte()?;
            let (h, w) = (r.word()?, r.word()?);
            return (w > 0 && h > 0).then_some((w, h));
        }
        if marker == 0xDA {
            return None;
        }
        for _ in 0..len {
            r.byte()?;
        }
    }
}

/// Shades to dither to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tones {
    /// Black and white (levels 0 and 3).
    Two,
    /// The panel's four gray levels, 0 (black) to 3 (white).
    Four,
    /// Black and white by Atkinson dithering, which drops a quarter of the
    /// error: solid blacks and whites with little speckle. For thumbnails (as
    /// CrossPoint makes them).
    Crisp,
}

/// Box-average shrinking and error-diffusion dithering, one row at a time.
struct Shrink {
    src: (usize, usize),
    dst: (usize, usize),
    sums: Vec<u32>,
    /// Diffused error for this and the next two output rows, with two spare
    /// cells each side.
    err: [Vec<i16>; 3],
    src_y: usize,
    dst_y: usize,
    rows: u32,
    tones: Tones,
}

impl Shrink {
    /// `dst` must not exceed `src` in either direction.
    fn new(src: (usize, usize), dst: (usize, usize), tones: Tones) -> Self {
        Self {
            tones,
            src,
            dst,
            sums: vec![0; dst.0],
            err: [
                vec![0; dst.0 + 4],
                vec![0; dst.0 + 4],
                vec![0; dst.0 + 4],
            ],
            src_y: 0,
            dst_y: 0,
            rows: 0,
        }
    }

    /// Add one source row; `plot(x, y, level)` receives finished rows.
    fn row(&mut self, pixels: &[u8], plot: &mut dyn FnMut(u16, u16, u8)) {
        let ((sw, sh), (dw, dh)) = (self.src, self.dst);
        if self.dst_y >= dh {
            return;
        }
        for (x, sum) in self.sums.iter_mut().enumerate() {
            let span = &pixels[x * sw / dw..(x + 1) * sw / dw];
            *sum += span.iter().map(|&p| u32::from(p)).sum::<u32>();
        }
        self.rows += 1;
        self.src_y += 1;
        if self.src_y < (self.dst_y + 1) * sh / dh {
            return;
        }

        for x in 0..dw {
            let width = ((x + 1) * sw / dw - x * sw / dw) as u32;
            let value = (self.sums[x] / (width * self.rows)) as i32;
            let at = x + 2;
            // Floyd–Steinberg keeps sixteenths, Atkinson whole levels.
            let carried = i32::from(self.err[0][at]);
            let level = value
                + match self.tones {
                    Tones::Crisp => carried,
                    _ => carried / 16,
                };
            let level = level.clamp(-255, 510);
            let shade = match self.tones {
                Tones::Two | Tones::Crisp => {
                    if level < 128 {
                        0
                    } else {
                        3
                    }
                }
                Tones::Four => ((level + 42) / 85).clamp(0, 3),
            };
            let error = (level - shade * 85) as i16;
            let [now, next, after] = &mut self.err;
            if self.tones == Tones::Crisp {
                let part = error / 8;
                now[at + 1] += part;
                now[at + 2] += part;
                next[at - 1] += part;
                next[at] += part;
                next[at + 1] += part;
                after[at] += part;
            } else {
                now[at + 1] += error * 7;
                next[at - 1] += error * 3;
                next[at] += error * 5;
                next[at + 1] += error;
            }
            plot(x as u16, self.dst_y as u16, shade as u8);
        }
        self.sums.fill(0);
        self.rows = 0;
        self.dst_y += 1;
        self.err.rotate_left(1);
        self.err[2].fill(0);
    }
}

/// Decode a JPEG, shrunk to fit and centred in a `box_w` x `box_h` box.
/// `plot` receives every pixel of the picture in box coordinates with its
/// level, 0 (black) to 3 (white). The result is the same on every call.
pub fn draw_jpeg<R: ByteRead>(
    reader: R,
    box_w: u16,
    box_h: u16,
    tones: Tones,
    plot: &mut dyn FnMut(u16, u16, u8),
) -> Result<(), PictureError> {
    let mut workspace = vec![0u8; WORKSPACE];
    let mut decoder = JpegDecoder::new(&mut workspace[..], Buffered::new(reader))
        .map_err(|_| PictureError::Unsupported)?;
    let (w, h) = (decoder.width(), decoder.height());
    let (tw, th) = fit(w, h, box_w, box_h);

    // Let the decoder halve as far as it can without going below the target.
    let scale = [Scale::Eighth, Scale::Quarter, Scale::Half]
        .into_iter()
        .find(|s| w >> s.shift() >= tw && h >> s.shift() >= th)
        .unwrap_or(Scale::None);
    let (sw, sh) = (
        usize::from(w >> scale.shift()),
        usize::from(h >> scale.shift()),
    );
    if sw > MAX_BAND_WIDTH {
        return Err(PictureError::TooLarge);
    }
    if sw < usize::from(tw) || sh < usize::from(th) {
        return Err(PictureError::Unsupported);
    }

    let (left, top) = (
        box_w.saturating_sub(tw) / 2,
        box_h.saturating_sub(th) / 2,
    );
    let mut place = |x: u16, y: u16, level| plot(left + x, top + y, level);
    let mut shrink = Shrink::new((sw, sh), (tw.into(), th.into()), tones);
    let mut band = vec![0u8; sw * BAND_ROWS];

    decoder
        .decode(scale, PixelFormat::Grayscale, &mut |data: &[u8], r: &Rect| {
            let (x0, x1) = (usize::from(r.left), usize::from(r.right) + 1);
            let rows = usize::from(r.bottom - r.top) + 1;
            if x1 > sw || rows > BAND_ROWS || data.len() < (x1 - x0) * rows {
                return false;
            }
            for (y, line) in data.chunks_exact(x1 - x0).take(rows).enumerate() {
                band[y * sw + x0..y * sw + x1].copy_from_slice(line);
            }
            // Blocks arrive left to right: the last one completes the band.
            if x1 == sw {
                for line in band.chunks_exact(sw).take(rows) {
                    shrink.row(line, &mut place);
                }
            }
            true
        })
        .map_err(|_| PictureError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epub::EpubError;

    struct Bytes<'a>(&'a [u8]);
    impl ByteRead for Bytes<'_> {
        fn read(&mut self, out: &mut [u8]) -> Result<usize, EpubError> {
            // Deliberately short reads.
            let n = out.len().min(self.0.len()).min(7);
            out[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    const GRAY: &[u8] = include_bytes!("../tests/assets/split_gray.jpg");
    const COLOUR: &[u8] = include_bytes!("../tests/assets/split_420.jpg");

    /// Black-pixel map and how often each pixel was plotted.
    fn draw(data: &[u8], bw: u16, bh: u16) -> (Vec<bool>, Vec<u8>) {
        let n = usize::from(bw) * usize::from(bh);
        let (mut black, mut hits) = (vec![false; n], vec![0u8; n]);
        draw_jpeg(Bytes(data), bw, bh, Tones::Two, &mut |x, y, level| {
            let at = usize::from(y) * usize::from(bw) + usize::from(x);
            black[at] = level == 0;
            hits[at] += 1;
        })
        .unwrap();
        (black, hits)
    }

    #[test]
    fn fit_keeps_aspect_and_never_enlarges() {
        assert_eq!(fit(480, 800, 432, 744), (432, 720));
        assert_eq!(fit(800, 400, 432, 744), (432, 216));
        assert_eq!(fit(100, 50, 432, 744), (100, 50));
        assert_eq!(fit(1, 60000, 10, 10), (1, 10));
    }

    #[test]
    fn jpeg_names() {
        assert!(is_jpeg_name("a/b.JPG") && is_jpeg_name("c.jpeg"));
        assert!(!is_jpeg_name("d.svg") && !is_jpeg_name("e.png") && !is_jpeg_name("jpg.png"));
    }

    #[test]
    fn size_comes_from_the_header() {
        assert_eq!(jpeg_size(Bytes(GRAY)), Some((64, 48)));
        assert_eq!(jpeg_size(Bytes(COLOUR)), Some((64, 48)));
        assert_eq!(jpeg_size(Bytes(b"\x89PNG\r\n")), None);
        assert_eq!(jpeg_size(Bytes(&GRAY[..8])), None);
    }

    #[test]
    fn draws_every_pixel_once_at_any_size() {
        for data in [GRAY, COLOUR] {
            // Exact, shrunk by the resampler, and pre-scaled by the decoder.
            for (w, h) in [(64u16, 48u16), (40, 30), (16, 12), (5, 3)] {
                let (black, hits) = draw(data, w, h);
                let (tw, th) = fit(64, 48, w, h);
                assert_eq!(
                    hits.iter().filter(|&&n| n == 1).count(),
                    usize::from(tw) * usize::from(th),
                    "{w}x{h}"
                );
                assert!(hits.iter().all(|&n| n <= 1));
                if w >= 16 {
                    let row = usize::from(h / 2) * usize::from(w);
                    assert!(black[row + 2], "{w}x{h} left is black");
                    assert!(!black[row + usize::from(w) - 3], "{w}x{h} right is white");
                }
            }
        }
    }

    #[test]
    fn centres_in_a_larger_box() {
        let (_, hits) = draw(GRAY, 100, 60);
        assert_eq!(hits[6 * 100 + 18], 1);
        assert_eq!(hits[6 * 100 + 17], 0);
        assert_eq!(hits[5 * 100 + 18], 0);
    }

    #[test]
    fn mid_gray_dithers_to_about_half_black() {
        let mut shrink = Shrink::new((200, 200), (100, 100), Tones::Two);
        let mut black = 0;
        for _ in 0..200 {
            shrink.row(&[128; 200], &mut |_, _, level| black += u32::from(level == 0));
        }
        assert!((4700..=5300).contains(&black), "{black}");
    }

    #[test]
    fn crisp_keeps_solids_clean_and_still_shades_midtones() {
        let black_share = |gray: u8| {
            let mut shrink = Shrink::new((100, 100), (100, 100), Tones::Crisp);
            let mut black = 0u32;
            for _ in 0..100 {
                shrink.row(&[gray; 100], &mut |_, _, level| black += u32::from(level == 0));
            }
            black / 100
        };
        // Near-black and near-white lose their speckle altogether.
        assert_eq!(black_share(20), 100);
        assert_eq!(black_share(235), 0);
        assert!((35..=65).contains(&black_share(128)), "{}", black_share(128));
        assert!(black_share(80) > black_share(128));
    }

    #[test]
    fn four_tones_keep_the_average_brightness() {
        // Exact levels pass through; values between mix the two neighbours.
        for gray in [0u8, 40, 85, 128, 170, 220, 255] {
            let mut shrink = Shrink::new((100, 100), (100, 100), Tones::Four);
            let mut count = [0u32; 4];
            for _ in 0..100 {
                shrink.row(&[gray; 100], &mut |_, _, level| count[usize::from(level)] += 1);
            }
            let mean: u32 = (0..4).map(|l| count[l] * l as u32 * 85).sum::<u32>() / 10_000;
            assert!(mean.abs_diff(gray.into()) <= 3, "{gray}: {mean} {count:?}");
            if gray % 85 == 0 {
                assert_eq!(count[usize::from(gray / 85)], 10_000, "{gray}");
            }
        }
    }

    #[test]
    fn damaged_data_is_an_error_not_a_panic() {
        for cut in [0, 1, 20, GRAY.len() / 2] {
            let r = draw_jpeg(Bytes(&GRAY[..cut]), 64, 48, Tones::Four, &mut |_, _, _| {});
            assert!(r.is_err(), "cut {cut}");
        }
        let mut oversized_table = GRAY.to_vec();
        // Claim 255 codes of one length in the first Huffman table.
        let dht = oversized_table
            .windows(2)
            .position(|w| w == [0xFF, 0xC4])
            .unwrap();
        oversized_table[dht + 5] = 255;
        oversized_table[dht + 6] = 255;
        assert!(draw_jpeg(Bytes(&oversized_table), 64, 48, Tones::Two, &mut |_, _, _| {}).is_err());
    }
}
