//! On-card layout under the constraints of the firmware's FAT driver, which
//! can neither create long file names nor rename.
//!
//! - Every name is 8.3: `QUIRE/CACHE/<8 hex>/META.BIN`.
//! - Records that must survive a power cut are written alternately to two
//!   checksummed slot files, so the previous copy stays intact.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::epub::{EpubError, Source};

pub const STATE_DIR: &str = "QUIRE";
pub const CACHE_DIR: &str = "CACHE";
pub const META_FILE: &str = "META.BIN";
pub const COVER_FILE: &str = "COVER.BIN";
pub const PROGRESS_FILES: [&str; 2] = ["PROGA.BIN", "PROGB.BIN"];
/// Hardcover offline queue slots, directly under `STATE_DIR`.
pub const SYNC_FILES: [&str; 2] = ["SYNCA.BIN", "SYNCB.BIN"];

/// Cover thumbnails, one file per book, under `STATE_DIR`.
pub const THUMB_DIR: &str = "THUMB";
/// Last-read book slots, directly under `STATE_DIR`.
pub const LAST_FILES: [&str; 2] = ["LASTA.BIN", "LASTB.BIN"];

/// Bytes hashed from each end of a book.
pub const ID_SPAN: u64 = 64 * 1024;

pub type BookId = [u8; 16];

/// Identify a book by its size and its first and last `ID_SPAN` bytes, so
/// indexing never reads whole files. The tail of a ZIP holds the central
/// directory (a CRC per entry), so edits in the middle still change the id.
pub fn book_id<S: Source>(src: &mut S) -> Result<BookId, EpubError> {
    let len = src.len();
    let mut lanes = [0xcbf2_9ce4_8422_2325u64, 0x8422_2325_cbf2_9ce4u64];
    let mut mix = |bytes: &[u8]| {
        for &x in bytes {
            lanes[0] = (lanes[0] ^ x as u64).wrapping_mul(0x0100_0000_01b3);
            lanes[1] = (lanes[1] ^ x as u64).wrapping_mul(0x0000_0100_0000_01b3 ^ 0x10);
        }
    };
    mix(&len.to_le_bytes());

    let head = len.min(ID_SPAN);
    let tail = len.saturating_sub(ID_SPAN).max(head);
    let mut buf = [0u8; 512];
    for (mut at, end) in [(0, head), (tail, len)] {
        while at < end {
            let n = (end - at).min(buf.len() as u64) as usize;
            src.read_exact_at(at, &mut buf[..n])?;
            mix(&buf[..n]);
            at += n as u64;
        }
    }

    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&lanes[0].to_le_bytes());
    id[8..].copy_from_slice(&lanes[1].to_le_bytes());
    Ok(id)
}

/// Cache directory name: the first 4 id bytes. Records inside carry the full
/// id, which is how a (very unlikely) clash is detected.
pub fn cache_dir_name(id: &BookId) -> String {
    format!("{:02X}{:02X}{:02X}{:02X}", id[0], id[1], id[2], id[3])
}

pub fn layout_file_name(chapter: u16) -> String {
    format!("C{chapter:05}.LAY")
}

// ------------------------------------------------------------ Slot records

/// `seq: u32 | len: u32 | payload | crc32: u32`, little-endian.
const SLOT_HEADER: usize = 8;
const SLOT_CRC: usize = 4;

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

pub fn encode_slot(seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(SLOT_HEADER + payload.len() + SLOT_CRC);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// `None` for a missing, torn or corrupt slot. Bytes after the record are
/// ignored, so a shorter record may overwrite a longer one in place.
pub fn decode_slot(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let word = |at: usize| {
        let b = bytes.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(b.try_into().ok()?))
    };
    let seq = word(0)?;
    let end = SLOT_HEADER.checked_add(word(4)? as usize)?;
    if crc32(bytes.get(..end)?) != word(end)? {
        return None;
    }
    Some((seq, &bytes[SLOT_HEADER..end]))
}

/// The newest valid record, and where and with what sequence to write next.
#[derive(Debug, PartialEq, Eq)]
pub struct Slots<'a> {
    pub current: Option<&'a [u8]>,
    pub next_slot: usize,
    pub next_seq: u32,
}

pub fn read_slots<'a>(a: &'a [u8], b: &'a [u8]) -> Slots<'a> {
    let newest = match (decode_slot(a), decode_slot(b)) {
        // Wrapping comparison: still correct when the sequence overflows.
        (Some(x), Some(y)) if (y.0.wrapping_sub(x.0) as i32) > 0 => Some((1, y)),
        (Some(x), _) => Some((0, x)),
        (None, Some(y)) => Some((1, y)),
        (None, None) => None,
    };
    match newest {
        Some((slot, (seq, payload))) => Slots {
            current: Some(payload),
            next_slot: 1 - slot,
            next_seq: seq.wrapping_add(1),
        },
        None => Slots {
            current: None,
            next_slot: 0,
            next_seq: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epub::SliceSource;
    use alloc::vec;

    fn id(bytes: &[u8]) -> BookId {
        book_id(&mut SliceSource(bytes)).unwrap()
    }

    #[test]
    fn book_id_covers_size_and_both_ends_only() {
        let span = ID_SPAN as usize;
        let base = vec![7u8; 3 * span];
        let changed = |at: usize| {
            let mut v = base.clone();
            v[at] ^= 1;
            id(&v) != id(&base)
        };
        assert!(changed(0) && changed(span - 1));
        assert!(changed(2 * span) && changed(3 * span - 1));
        assert!(!changed(span) && !changed(2 * span - 1));
        assert_ne!(id(&base), id(&base[1..]));
    }

    #[test]
    fn book_id_reads_every_byte_of_a_small_file() {
        for len in [1usize, 513, ID_SPAN as usize + 1] {
            let base = vec![3u8; len];
            for at in [0, len / 2, len - 1] {
                let mut v = base.clone();
                v[at] ^= 1;
                assert_ne!(id(&v), id(&base), "len {len} at {at}");
            }
        }
    }

    #[test]
    fn names_are_8_3() {
        let id = [0xAB; 16];
        assert_eq!(cache_dir_name(&id), "ABABABAB");
        let mut names = vec![STATE_DIR, CACHE_DIR, META_FILE, COVER_FILE];
        names.extend(PROGRESS_FILES);
        names.extend(SYNC_FILES);
        names.extend(LAST_FILES);
        names.push(THUMB_DIR);
        let layout = layout_file_name(u16::MAX);
        names.push(&layout);
        for n in names {
            let (base, ext) = n.split_once('.').unwrap_or((n, ""));
            assert!((1..=8).contains(&base.len()) && ext.len() <= 3, "{n}");
        }
    }

    #[test]
    fn crc_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn writes_alternate_and_the_newest_wins() {
        let mut files = [Vec::new(), Vec::new()];
        for i in 0u8..5 {
            let s = read_slots(&files[0], &files[1]);
            let (slot, seq) = (s.next_slot, s.next_seq);
            assert_eq!(slot, i as usize % 2);
            files[slot] = encode_slot(seq, &[i]);
            assert_eq!(read_slots(&files[0], &files[1]).current, Some(&[i][..]));
        }
    }

    #[test]
    fn a_torn_or_corrupt_write_keeps_the_previous_record() {
        let old = encode_slot(4, b"old");
        let new = encode_slot(5, b"newer");
        for cut in 0..new.len() {
            let s = read_slots(&old, &new[..cut]);
            assert_eq!(s.current, Some(&b"old"[..]), "cut {cut}");
            assert_eq!((s.next_slot, s.next_seq), (1, 5));
        }
        for at in 0..new.len() {
            let mut bad = new.clone();
            bad[at] ^= 0x10;
            assert_eq!(read_slots(&old, &bad).current, Some(&b"old"[..]), "{at}");
        }
    }

    #[test]
    fn stale_tail_and_sequence_wrap_are_handled() {
        let mut long = encode_slot(u32::MAX, b"before");
        long.extend_from_slice(b"leftover");
        let wrapped = encode_slot(0, b"after");
        assert_eq!(decode_slot(&long).unwrap().1, b"before");
        assert_eq!(read_slots(&long, &wrapped).current, Some(&b"after"[..]));
        assert_eq!(decode_slot(&[0xFF; 32]), None);
    }
}
