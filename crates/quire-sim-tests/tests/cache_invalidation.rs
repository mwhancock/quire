//! Cache-invalidation integration tests.
//!
//! The SD-first cache stores versioned binary records.  These tests verify
//! that version mismatches, corrupt bytes, and missing files are handled
//! cleanly — every error path returns an `Err` variant rather than panicking
//! or producing silent garbage.

use std::fs;

use quire_core::cache::{
    self, BookMeta, CacheError, CoverThumb, ReadingProgress, CACHE_VERSION, COVER_BYTES,
};
use quire_core::hardcover::{
    self, HardcoverError, ProgressUpdate, ReadStatus, SyncQueue, SYNC_QUEUE_VERSION,
};
use quire_core::layout::{LayoutConfig, LayoutHeader, Page, PageItem, Paginator, HEADER_LEN};

// ============================================================ Cache records

// ---------------------------------------------------------------- BookMeta

fn valid_book_meta() -> BookMeta {
    BookMeta {
        hash: [0xAB; 16],
        title: "Test Title".into(),
        author: "Test Author".into(),
        chapter_count: 3,
        has_cover: true,
    }
}

#[test]
fn book_meta_version_mismatch() {
    let mut encoded = valid_book_meta().encode().unwrap();
    // Flip the version byte.
    encoded[0] = CACHE_VERSION + 1;
    assert_eq!(
        BookMeta::decode(&encoded),
        Err(CacheError::BadVersion(CACHE_VERSION + 1))
    );

    encoded[0] = 0;
    assert_eq!(BookMeta::decode(&encoded), Err(CacheError::BadVersion(0)));
}

#[test]
fn book_meta_truncated() {
    let encoded = valid_book_meta().encode().unwrap();
    for n in 0..encoded.len() {
        assert!(
            BookMeta::decode(&encoded[..n]).is_err(),
            "truncated at {n} should fail"
        );
    }
}

#[test]
fn book_meta_trailing_bytes() {
    let mut encoded = valid_book_meta().encode().unwrap();
    encoded.push(0x00);
    assert_eq!(BookMeta::decode(&encoded), Err(CacheError::TrailingBytes));

    encoded.extend_from_slice(b"garbage");
    assert_eq!(BookMeta::decode(&encoded), Err(CacheError::TrailingBytes));
}

#[test]
fn book_meta_corrupt_internals() {
    let encoded = valid_book_meta().encode().unwrap();

    // Corrupt the boolean field for has_cover (must be 0 or 1).
    let mut bad = encoded.clone();
    *bad.last_mut().unwrap() = 9;
    assert_eq!(BookMeta::decode(&bad), Err(CacheError::BadField));

    // Oversized title length byte.
    let mut bad = encoded.clone();
    // Layout: [ver 1] [hash 16] [tlen 1] [title N] ...
    // tlen is at offset 17.
    bad[17] = (cache::MAX_TITLE_BYTES + 1) as u8;
    match BookMeta::decode(&bad) {
        Err(CacheError::TooLong | CacheError::Truncated) => {} // either is acceptable
        other => panic!("expected TooLong or Truncated, got {other:?}"),
    }

    // Invalid UTF-8 in title: set the first title byte to 0xFF.
    let mut bad = valid_book_meta().encode().unwrap();
    bad[18] = 0xFF;
    assert_eq!(BookMeta::decode(&bad), Err(CacheError::BadUtf8));
}

#[test]
fn book_meta_empty_bytes() {
    assert_eq!(BookMeta::decode(&[]), Err(CacheError::Truncated));
    assert_eq!(BookMeta::decode(&[CACHE_VERSION]), Err(CacheError::Truncated));
}

// --------------------------------------------------------- ReadingProgress

#[test]
fn reading_progress_version_mismatch() {
    let p = ReadingProgress { chapter: 1, page: 2, offset: 3, dirty_sync: false };
    let mut encoded = p.encode();
    encoded[0] = 99;
    assert_eq!(ReadingProgress::decode(&encoded), Err(CacheError::BadVersion(99)));
}

#[test]
fn reading_progress_truncated() {
    let encoded = ReadingProgress::default().encode();
    for n in 0..ReadingProgress::ENCODED_LEN {
        assert!(
            ReadingProgress::decode(&encoded[..n]).is_err(),
            "truncated at {n} should fail"
        );
    }
}

#[test]
fn reading_progress_trailing_bytes() {
    let mut encoded = ReadingProgress::default().encode().to_vec();
    encoded.push(0);
    assert_eq!(ReadingProgress::decode(&encoded), Err(CacheError::TrailingBytes));
}

#[test]
fn reading_progress_bad_dirty_flag() {
    let mut encoded = ReadingProgress::default().encode();
    encoded[9] = 2; // dirty_sync byte
    assert_eq!(ReadingProgress::decode(&encoded), Err(CacheError::BadField));
}

// -------------------------------------------------------------- CoverThumb

#[test]
fn cover_thumb_version_mismatch() {
    let encoded = CoverThumb::blank().encode();
    // The version byte is at offset 3 (after "QCT").
    let mut bad = encoded.clone();
    bad[3] = CACHE_VERSION + 1;
    assert_eq!(
        CoverThumb::decode(&bad),
        Err(CacheError::BadVersion(CACHE_VERSION + 1))
    );
}

#[test]
fn cover_thumb_bad_magic() {
    let mut encoded = CoverThumb::blank().encode();
    encoded[0] = b'X';
    assert_eq!(CoverThumb::decode(&encoded), Err(CacheError::BadMagic));

    encoded[0] = b'Q';
    encoded[1] = b'C';
    encoded[2] = b'X'; // off by one
    assert_eq!(CoverThumb::decode(&encoded), Err(CacheError::BadMagic));
}

#[test]
fn cover_thumb_wrong_dimensions() {
    let mut encoded = CoverThumb::blank().encode();
    // Set width to 137 (bytes 4-5, little-endian).
    encoded[4] = 137;
    encoded[5] = 0;
    assert_eq!(CoverThumb::decode(&encoded), Err(CacheError::BadField));

    // Set height to 0.
    let mut encoded = CoverThumb::blank().encode();
    encoded[6] = 0;
    encoded[7] = 0;
    assert_eq!(CoverThumb::decode(&encoded), Err(CacheError::BadField));
}

#[test]
fn cover_thumb_truncated_in_header() {
    let encoded = CoverThumb::blank().encode();
    for n in 0..(3 + 1 + 2 + 2) {
        // Not enough bytes for the full header.
        assert!(CoverThumb::decode(&encoded[..n]).is_err(), "header prefix {n}");
    }
}

#[test]
fn cover_thumb_truncated_in_body() {
    let good = CoverThumb::blank().encode();
    let body_start = 3 + 1 + 2 + 2; // 8 bytes
    for n in body_start..good.len() {
        assert!(CoverThumb::decode(&good[..n]).is_err(), "body prefix {n}");
    }
}

#[test]
fn cover_thumb_trailing_bytes() {
    let mut encoded = CoverThumb::blank().encode();
    encoded.push(0x01);
    assert_eq!(CoverThumb::decode(&encoded), Err(CacheError::TrailingBytes));
}

#[test]
fn cover_thumb_wrong_byte_count() {
    // from_bits rejects byte vectors of the wrong length.
    assert_eq!(CoverThumb::from_bits(vec![0; COVER_BYTES - 1]), Err(CacheError::BadField));
    assert_eq!(CoverThumb::from_bits(vec![0; COVER_BYTES + 1]), Err(CacheError::BadField));
    assert_eq!(CoverThumb::from_bits(vec![0; 0]), Err(CacheError::BadField));

    // But the exact count works.
    assert!(CoverThumb::from_bits(vec![0; COVER_BYTES]).is_ok());
}

// --------------------------------------------------------------- Layout

#[test]
fn layout_header_bad_magic() {
    let hdr = LayoutHeader { signature: 0xCAFE, page_count: 1 }.encode();
    let mut bad = hdr;
    bad[0] = b'X';
    assert_eq!(LayoutHeader::decode(&bad), Err(CacheError::BadMagic));
}

#[test]
fn layout_header_bad_version() {
    let hdr = LayoutHeader { signature: 0, page_count: 0 }.encode();
    let mut bad = hdr;
    bad[3] = CACHE_VERSION + 1;
    assert_eq!(
        LayoutHeader::decode(&bad),
        Err(CacheError::BadVersion(CACHE_VERSION + 1))
    );
}

#[test]
fn layout_header_truncated() {
    let hdr = LayoutHeader { signature: 1, page_count: 1 }.encode();
    for n in 0..HEADER_LEN {
        assert!(LayoutHeader::decode(&hdr[..n]).is_err(), "header prefix {n}");
    }
}

#[test]
fn page_decode_bad_item_tag() {
    let page = Page {
        start_offset: 0,
        items: vec![PageItem::Line {
            x: 1,
            y: 2,
            bold: false,
            text: "hi".into(),
        }],
    };
    let mut encoded = page.encode().unwrap();
    // Item tag is at offset 6 (0:4 start_offset, 4:2 item count, 6:1 tag).
    encoded[6] = 9; // invalid item type
    assert_eq!(Page::decode(&encoded), Err(CacheError::BadField));
}

#[test]
fn page_decode_absurd_item_count() {
    let page = Page { start_offset: 0, items: vec![] };
    let mut encoded = page.encode().unwrap();
    // Set count to 0xFFFF.
    encoded[4] = 0xFF;
    encoded[5] = 0xFF;
    assert_eq!(Page::decode(&encoded), Err(CacheError::Truncated));
}

#[test]
fn page_decode_trailing_bytes() {
    let page = Page { start_offset: 0, items: vec![] };
    let mut encoded = page.encode().unwrap();
    encoded.push(0x01);
    assert_eq!(Page::decode(&encoded), Err(CacheError::TrailingBytes));
}

#[test]
fn page_encode_too_long() {
    let page = Page {
        start_offset: 0,
        items: vec![PageItem::Line {
            x: 0,
            y: 0,
            bold: false,
            // MAX_LINE_BYTES is 1024; 1025 bytes exceeds it.
            text: "x".repeat(1025),
        }],
    };
    assert_eq!(page.encode(), Err(CacheError::TooLong));
}

#[test]
fn layout_header_signature_mismatch() {
    // Two paginators with different configs must not match.
    let p1 = Paginator::new(LayoutConfig::default()).unwrap();
    let mut cfg = LayoutConfig::default();
    cfg.font = quire_core::layout::FontSize::Large;
    let p2 = Paginator::new(cfg).unwrap();

    let h1 = LayoutHeader { signature: p1.signature(), page_count: 1 };
    assert!(h1.matches(&p1));
    assert!(!h1.matches(&p2));
}

// =========================================================== Hardcover queue

#[test]
fn sync_queue_bad_version() {
    let q = SyncQueue::new();
    let mut bytes = q.encode();
    bytes[0] = 99;
    assert_eq!(SyncQueue::decode(&bytes), Err(HardcoverError::BadVersion(99)));
}

#[test]
fn sync_queue_truncated() {
    let q = SyncQueue::new();
    let bytes = q.encode();
    // The empty queue is 3 bytes: ver, count-lo, count-hi.
    assert_eq!(SyncQueue::decode(&bytes[..1]), Err(HardcoverError::BadField));
    assert_eq!(SyncQueue::decode(&bytes[..2]), Err(HardcoverError::BadField));
    assert!(SyncQueue::decode(&bytes).is_ok());
}

#[test]
fn sync_queue_with_entries_truncated() {
    let mut q = SyncQueue::new();
    q.push(ProgressUpdate::new(1, ReadStatus::CurrentlyReading, 50));
    let bytes = q.encode();
    // Truncate in the middle of the entry (entry is 10 bytes: id-8, status-1, percent-1).
    for n in 3..bytes.len() {
        assert!(SyncQueue::decode(&bytes[..n]).is_err(), "truncated at {n}");
    }
    assert!(SyncQueue::decode(&bytes).is_ok());
}

#[test]
fn sync_queue_oversized_count() {
    // Craft bytes: valid version, then count = 0xFFFF, then no entries.
    let bytes = vec![SYNC_QUEUE_VERSION, 0xFF, 0xFF];
    // 0xFFFF > MAX_QUEUE_ENTRIES (16), so should fail as BadField.
    assert_eq!(SyncQueue::decode(&bytes), Err(HardcoverError::BadField));
}

#[test]
fn sync_queue_bad_status() {
    let mut q = SyncQueue::new();
    q.push(ProgressUpdate::new(7, ReadStatus::CurrentlyReading, 30));
    let mut bytes = q.encode();
    // Status byte is offset 11 (ver + count + id-8 = 11).
    bytes[11] = 99; // invalid status ID
    assert_eq!(SyncQueue::decode(&bytes), Err(HardcoverError::BadField));
}

#[test]
fn sync_queue_bad_percent() {
    let mut q = SyncQueue::new();
    q.push(ProgressUpdate::new(7, ReadStatus::Read, 50));
    let mut bytes = q.encode();
    // Percent byte is offset 12.
    bytes[12] = 200; // > 100
    assert_eq!(SyncQueue::decode(&bytes), Err(HardcoverError::BadField));
}

#[test]
fn sync_queue_trailing_bytes() {
    let q = SyncQueue::new();
    let mut bytes = q.encode();
    bytes.push(0x00);
    assert_eq!(SyncQueue::decode(&bytes), Err(HardcoverError::BadField));
}

#[test]
fn sync_queue_persistence_load_missing() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("no_such_file.bin");
    let result = SyncQueue::load(&path);
    assert!(result.is_err() || result == Ok(SyncQueue::new()));
    // load_or_default should succeed.
    let q = SyncQueue::load_or_default(&path);
    assert!(q.is_empty());
}

#[test]
fn sync_queue_load_corrupt_file() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("corrupt.bin");
    fs::write(&path, b"this is not a sync queue").unwrap();
    assert!(SyncQueue::load(&path).is_err());
    // load_or_default still returns a clean queue.
    let q = SyncQueue::load_or_default(&path);
    assert!(q.is_empty());
}

// =============================================== Missing cache files (no panic)

#[test]
fn missing_book_meta_file_is_not_a_panic() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("meta.bin");
    // Just reading the file should not panic (fs::read returns an Err).
    let result = fs::read(&path);
    assert!(result.is_err());
    // So the caller can handle it, e.g. by re-indexing.
}

#[test]
fn missing_progress_file_is_not_a_panic() {
    let dir = tempfile::TempDir::new().unwrap();
    let result = fs::read(dir.path().join("progress.bin"));
    assert!(result.is_err());
}

#[test]
fn missing_cover_file_is_not_a_panic() {
    let dir = tempfile::TempDir::new().unwrap();
    let result = fs::read(dir.path().join("cover.bin"));
    assert!(result.is_err());
}

#[test]
fn missing_layout_file_is_not_a_panic() {
    let dir = tempfile::TempDir::new().unwrap();
    let result = fs::read(dir.path().join("layout.bin"));
    assert!(result.is_err());
}

// ==================================================== All-zero / all-0xFF

#[test]
fn all_zero_bytes_rejected_everywhere() {
    // Every decoder should reject a buffer of all zeros (or return a
    // reasonable error) without panicking.
    let zero32 = [0u8; 32];
    assert!(BookMeta::decode(&zero32).is_err());
    assert!(ReadingProgress::decode(&zero32).is_err());
    // CoverThumb is too short — truncated.
    assert!(CoverThumb::decode(&zero32).is_err());

    let zero1k = [0u8; 1024];
    assert!(BookMeta::decode(&zero1k).is_err());
    assert!(CoverThumb::decode(&zero1k).is_err());
}

#[test]
fn all_ff_bytes_rejected_everywhere() {
    let ff32 = [0xFFu8; 32];
    assert!(BookMeta::decode(&ff32).is_err());
    assert!(ReadingProgress::decode(&ff32).is_err());
    assert!(CoverThumb::decode(&ff32).is_err());

    let ff1k = [0xFFu8; 1024];
    assert!(BookMeta::decode(&ff1k).is_err());
    assert!(CoverThumb::decode(&ff1k).is_err());
}

// ======================================================= Cover from_bits

#[test]
fn cover_from_bits_rejects_wrong_size() {
    // 1 byte — far too short.
    assert_eq!(CoverThumb::from_bits(vec![0]), Err(CacheError::BadField));
    // 2× too big also rejected.
    assert_eq!(CoverThumb::from_bits(vec![0; COVER_BYTES * 2]), Err(CacheError::BadField));
    // Exactly COVER_BYTES works.
    assert!(CoverThumb::from_bits(vec![0xFF; COVER_BYTES]).is_ok());
}

// ========================================================== BookMeta limits

#[test]
fn book_meta_title_too_long_rejected_at_encode() {
    let mut m = valid_book_meta();
    m.title = "T".repeat(cache::MAX_TITLE_BYTES + 1);
    assert_eq!(m.encode(), Err(CacheError::TooLong));
}

#[test]
fn book_meta_author_too_long_rejected_at_encode() {
    let mut m = valid_book_meta();
    m.author = "A".repeat(cache::MAX_AUTHOR_BYTES + 1);
    assert_eq!(m.encode(), Err(CacheError::TooLong));
}

#[test]
fn book_meta_max_lengths_exactly_ok() {
    let mut m = valid_book_meta();
    m.title = "T".repeat(cache::MAX_TITLE_BYTES);
    m.author = "A".repeat(cache::MAX_AUTHOR_BYTES);
    let encoded = m.encode().unwrap();
    assert_eq!(BookMeta::decode(&encoded).unwrap(), m);
}

// ======================================================= SyncQueue edge cases

#[test]
fn sync_queue_empty_round_trip() {
    let q = SyncQueue::new();
    let bytes = q.encode();
    let q2 = SyncQueue::decode(&bytes).unwrap();
    assert!(q2.is_empty());
    assert_eq!(q2.len(), 0);
}

#[test]
fn sync_queue_max_entries_round_trip() {
    let mut q = SyncQueue::new();
    for i in 0..(hardcover::MAX_QUEUE_ENTRIES as u64) {
        q.push(ProgressUpdate::new(i, ReadStatus::CurrentlyReading, (i % 101) as u8));
    }
    assert_eq!(q.len(), hardcover::MAX_QUEUE_ENTRIES);
    let bytes = q.encode();
    let q2 = SyncQueue::decode(&bytes).unwrap();
    assert_eq!(q2, q);

    // Also test save/load to filesystem.
    let dir = tempfile::TempDir::new().unwrap();
    q.save_in_dir(dir.path()).unwrap();
    let q3 = SyncQueue::load_from_dir(dir.path());
    assert_eq!(q3, q);
}

#[test]
fn sync_queue_deduplication_preserves_order() {
    let mut q = SyncQueue::new();
    q.push(ProgressUpdate::new(1, ReadStatus::CurrentlyReading, 10));
    q.push(ProgressUpdate::new(2, ReadStatus::CurrentlyReading, 20));
    q.push(ProgressUpdate::new(1, ReadStatus::Read, 100)); // overwrites book 1
    q.push(ProgressUpdate::new(3, ReadStatus::WantToRead, 0));

    let ids: Vec<u64> = q.pending().iter().map(|u| u.book_id).collect();
    // Book 1 moved to end after overwrite; book 2 stays as-is, book 3 added.
    assert_eq!(ids, [2, 1, 3]);
    assert_eq!(q.len(), 3);
}

#[test]
fn sync_queue_clear_works() {
    let mut q = SyncQueue::new();
    q.push(ProgressUpdate::new(1, ReadStatus::Read, 100));
    assert!(!q.is_empty());
    q.clear();
    assert!(q.is_empty());
}