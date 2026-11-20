//! Compact, versioned binary records stored under `.quire/cache/<hash>/`.
//!
//! All integers are little-endian. Every record starts with a version byte
//! (`BookMeta`, `ReadingProgress`) or a magic + version header (`CoverThumb`);
//! any mismatch is reported as an error so the caller can discard and rebuild.

use alloc::string::String;
use alloc::vec::Vec;

pub const CACHE_VERSION: u8 = 1;

pub const MAX_TITLE_BYTES: usize = 96;
pub const MAX_AUTHOR_BYTES: usize = 64;

pub const COVER_W: usize = 136;
pub const COVER_H: usize = 204;
pub const COVER_STRIDE: usize = COVER_W.div_ceil(8);
pub const COVER_BYTES: usize = COVER_STRIDE * COVER_H;
const COVER_MAGIC: [u8; 3] = *b"QCT";
const COVER_HEADER_LEN: usize = 3 + 1 + 2 + 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheError {
    /// Input ended early.
    Truncated,
    /// Bytes remain after a complete record.
    TrailingBytes,
    /// Magic bytes did not match.
    BadMagic,
    /// Version byte differs from `CACHE_VERSION`.
    BadVersion(u8),
    /// Title or author exceeds its maximum length.
    TooLong,
    /// Invalid UTF-8 in a string field.
    BadUtf8,
    /// A field holds an out-of-range value (e.g. bool byte > 1, wrong dimensions).
    BadField,
}

struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], CacheError> {
        if self.buf.len() < n {
            return Err(CacheError::Truncated);
        }
        let (head, tail) = self.buf.split_at(n);
        self.buf = tail;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, CacheError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, CacheError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, CacheError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn bool(&mut self) -> Result<bool, CacheError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(CacheError::BadField),
        }
    }
    fn string(&mut self, max: usize) -> Result<String, CacheError> {
        let len = self.u8()? as usize;
        if len > max {
            return Err(CacheError::TooLong);
        }
        let bytes = self.take(len)?;
        core::str::from_utf8(bytes)
            .map(String::from)
            .map_err(|_| CacheError::BadUtf8)
    }
    fn finish(self) -> Result<(), CacheError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(CacheError::TrailingBytes)
        }
    }
}

fn check_version(v: u8) -> Result<(), CacheError> {
    if v == CACHE_VERSION {
        Ok(())
    } else {
        Err(CacheError::BadVersion(v))
    }
}

// ---------------------------------------------------------------- BookMeta

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookMeta {
    pub hash: [u8; 16],
    pub title: String,
    pub author: String,
    pub chapter_count: u16,
    pub has_cover: bool,
}

impl BookMeta {
    /// Layout: `ver u8 | hash[16] | tlen u8 | title | alen u8 | author | chapters u16 | has_cover u8`.
    pub fn encode(&self) -> Result<Vec<u8>, CacheError> {
        if self.title.len() > MAX_TITLE_BYTES || self.author.len() > MAX_AUTHOR_BYTES {
            return Err(CacheError::TooLong);
        }
        let mut out = Vec::with_capacity(1 + 16 + 1 + self.title.len() + 1 + self.author.len() + 3);
        out.push(CACHE_VERSION);
        out.extend_from_slice(&self.hash);
        out.push(self.title.len() as u8);
        out.extend_from_slice(self.title.as_bytes());
        out.push(self.author.len() as u8);
        out.extend_from_slice(self.author.as_bytes());
        out.extend_from_slice(&self.chapter_count.to_le_bytes());
        out.push(self.has_cover as u8);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CacheError> {
        let mut r = Reader { buf: bytes };
        check_version(r.u8()?)?;
        let mut hash = [0u8; 16];
        hash.copy_from_slice(r.take(16)?);
        let title = r.string(MAX_TITLE_BYTES)?;
        let author = r.string(MAX_AUTHOR_BYTES)?;
        let chapter_count = r.u16()?;
        let has_cover = r.bool()?;
        r.finish()?;
        Ok(Self { hash, title, author, chapter_count, has_cover })
    }
}

// --------------------------------------------------------- ReadingProgress

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadingProgress {
    pub chapter: u16,
    pub page: u16,
    pub offset: u32,
    /// True when progress changed since the last successful Hardcover sync.
    pub dirty_sync: bool,
}

impl ReadingProgress {
    pub const ENCODED_LEN: usize = 1 + 2 + 2 + 4 + 1;

    pub fn encode(&self) -> [u8; Self::ENCODED_LEN] {
        let mut out = [0u8; Self::ENCODED_LEN];
        out[0] = CACHE_VERSION;
        out[1..3].copy_from_slice(&self.chapter.to_le_bytes());
        out[3..5].copy_from_slice(&self.page.to_le_bytes());
        out[5..9].copy_from_slice(&self.offset.to_le_bytes());
        out[9] = self.dirty_sync as u8;
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CacheError> {
        let mut r = Reader { buf: bytes };
        check_version(r.u8()?)?;
        let chapter = r.u16()?;
        let page = r.u16()?;
        let offset = r.u32()?;
        let dirty_sync = r.bool()?;
        r.finish()?;
        Ok(Self { chapter, page, offset, dirty_sync })
    }
}

// -------------------------------------------------------------- CoverThumb

/// 136x204 1-bit packed bitmap. Rows are `COVER_STRIDE` bytes, MSB = leftmost
/// pixel, bit value 1 = black, 0 = white.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverThumb {
    bits: Vec<u8>,
}

impl CoverThumb {
    pub const ENCODED_LEN: usize = COVER_HEADER_LEN + COVER_BYTES;

    /// All-white thumbnail.
    pub fn blank() -> Self {
        Self { bits: alloc::vec![0u8; COVER_BYTES] }
    }

    /// Wrap existing packed bits; must be exactly `COVER_BYTES` long.
    pub fn from_bits(bits: Vec<u8>) -> Result<Self, CacheError> {
        if bits.len() != COVER_BYTES {
            return Err(CacheError::BadField);
        }
        Ok(Self { bits })
    }

    pub fn bits(&self) -> &[u8] {
        &self.bits
    }

    /// Out-of-range reads return white.
    pub fn get(&self, x: usize, y: usize) -> bool {
        if x >= COVER_W || y >= COVER_H {
            return false;
        }
        self.bits[y * COVER_STRIDE + x / 8] & (0x80 >> (x % 8)) != 0
    }

    /// Out-of-range writes are ignored.
    pub fn set(&mut self, x: usize, y: usize, black: bool) {
        if x >= COVER_W || y >= COVER_H {
            return;
        }
        let m = 0x80u8 >> (x % 8);
        let b = &mut self.bits[y * COVER_STRIDE + x / 8];
        if black {
            *b |= m;
        } else {
            *b &= !m;
        }
    }

    /// Header: `"QCT" | ver u8 | width u16 | height u16`, then packed bits.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::ENCODED_LEN);
        out.extend_from_slice(&COVER_MAGIC);
        out.push(CACHE_VERSION);
        out.extend_from_slice(&(COVER_W as u16).to_le_bytes());
        out.extend_from_slice(&(COVER_H as u16).to_le_bytes());
        out.extend_from_slice(&self.bits);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CacheError> {
        let mut r = Reader { buf: bytes };
        if r.take(3)? != COVER_MAGIC {
            return Err(CacheError::BadMagic);
        }
        check_version(r.u8()?)?;
        let (w, h) = (r.u16()? as usize, r.u16()? as usize);
        if w != COVER_W || h != COVER_H {
            return Err(CacheError::BadField);
        }
        let bits = r.take(COVER_BYTES)?.to_vec();
        r.finish()?;
        Ok(Self { bits })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> BookMeta {
        BookMeta {
            hash: [7; 16],
            title: "Ünïcode Title — 書".into(),
            author: "A. Author".into(),
            chapter_count: 42,
            has_cover: true,
        }
    }

    #[test]
    fn meta_round_trip() {
        let m = meta();
        assert_eq!(BookMeta::decode(&m.encode().unwrap()).unwrap(), m);
    }

    #[test]
    fn meta_empty_and_max_strings() {
        let mut m = meta();
        m.title = String::new();
        m.author = String::new();
        m.has_cover = false;
        assert_eq!(BookMeta::decode(&m.encode().unwrap()).unwrap(), m);

        m.title = "t".repeat(MAX_TITLE_BYTES);
        m.author = "a".repeat(MAX_AUTHOR_BYTES);
        assert_eq!(BookMeta::decode(&m.encode().unwrap()).unwrap(), m);
    }

    #[test]
    fn meta_too_long_rejected() {
        let mut m = meta();
        m.title = "t".repeat(MAX_TITLE_BYTES + 1);
        assert_eq!(m.encode(), Err(CacheError::TooLong));
        let mut m = meta();
        m.author = "a".repeat(MAX_AUTHOR_BYTES + 1);
        assert_eq!(m.encode(), Err(CacheError::TooLong));
    }

    #[test]
    fn meta_corrupt_inputs() {
        let good = meta().encode().unwrap();
        assert_eq!(BookMeta::decode(&[]), Err(CacheError::Truncated));
        for n in 1..good.len() {
            assert!(BookMeta::decode(&good[..n]).is_err(), "prefix {n}");
        }
        let mut v = good.clone();
        v[0] = 2;
        assert_eq!(BookMeta::decode(&v), Err(CacheError::BadVersion(2)));
        let mut v = good.clone();
        v.push(0);
        assert_eq!(BookMeta::decode(&v), Err(CacheError::TrailingBytes));
        let mut v = good.clone();
        *v.last_mut().unwrap() = 9;
        assert_eq!(BookMeta::decode(&v), Err(CacheError::BadField));
        // Oversized title length byte.
        let mut v = good.clone();
        v[17] = (MAX_TITLE_BYTES + 1) as u8;
        assert_eq!(BookMeta::decode(&v), Err(CacheError::TooLong));
        // Invalid UTF-8 in title.
        let mut v = BookMeta { title: "ab".into(), ..meta() }.encode().unwrap();
        v[18] = 0xFF;
        assert_eq!(BookMeta::decode(&v), Err(CacheError::BadUtf8));
    }

    #[test]
    fn progress_round_trip() {
        for p in [
            ReadingProgress::default(),
            ReadingProgress { chapter: u16::MAX, page: u16::MAX, offset: u32::MAX, dirty_sync: true },
            ReadingProgress { chapter: 3, page: 12, offset: 98_765, dirty_sync: false },
        ] {
            let b = p.encode();
            assert_eq!(b.len(), ReadingProgress::ENCODED_LEN);
            assert_eq!(ReadingProgress::decode(&b).unwrap(), p);
        }
    }

    #[test]
    fn progress_corrupt_inputs() {
        let good = ReadingProgress { chapter: 1, page: 2, offset: 3, dirty_sync: true }.encode();
        assert_eq!(ReadingProgress::decode(&[]), Err(CacheError::Truncated));
        assert_eq!(ReadingProgress::decode(&good[..9]), Err(CacheError::Truncated));
        let mut v = good;
        v[0] = 0;
        assert_eq!(ReadingProgress::decode(&v), Err(CacheError::BadVersion(0)));
        let mut v = good.to_vec();
        v.push(0);
        assert_eq!(ReadingProgress::decode(&v), Err(CacheError::TrailingBytes));
        let mut v = good;
        v[9] = 2;
        assert_eq!(ReadingProgress::decode(&v), Err(CacheError::BadField));
    }

    #[test]
    fn cover_round_trip_and_pixels() {
        let mut c = CoverThumb::blank();
        assert!(!c.get(0, 0));
        c.set(0, 0, true);
        c.set(COVER_W - 1, COVER_H - 1, true);
        c.set(9, 5, true);
        c.set(COVER_W, 0, true); // ignored
        assert!(c.get(0, 0) && c.get(9, 5) && c.get(COVER_W - 1, COVER_H - 1));
        assert_eq!(c.bits()[0], 0x80);
        c.set(9, 5, false);
        assert!(!c.get(9, 5));

        let enc = c.encode();
        assert_eq!(enc.len(), CoverThumb::ENCODED_LEN);
        assert_eq!(CoverThumb::decode(&enc).unwrap(), c);
    }

    #[test]
    fn cover_corrupt_inputs() {
        let good = CoverThumb::blank().encode();
        assert_eq!(CoverThumb::decode(&[]), Err(CacheError::Truncated));
        assert_eq!(CoverThumb::decode(&good[..good.len() - 1]), Err(CacheError::Truncated));
        let mut v = good.clone();
        v[0] = b'X';
        assert_eq!(CoverThumb::decode(&v), Err(CacheError::BadMagic));
        let mut v = good.clone();
        v[3] = CACHE_VERSION + 1;
        assert_eq!(CoverThumb::decode(&v), Err(CacheError::BadVersion(CACHE_VERSION + 1)));
        let mut v = good.clone();
        v[4] = 100; // width
        assert_eq!(CoverThumb::decode(&v), Err(CacheError::BadField));
        let mut v = good.clone();
        v.push(0);
        assert_eq!(CoverThumb::decode(&v), Err(CacheError::TrailingBytes));
        assert_eq!(CoverThumb::from_bits(alloc::vec![0; 5]), Err(CacheError::BadField));
    }
}
