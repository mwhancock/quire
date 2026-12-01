//! End-to-end simulated-SD-card book lifecycle test.
//!
//! Uses a [`tempfile::TempDir`] as the "SD card" root and exercises the
//! complete pipeline: chunked multipart upload → EPUB parsing & indexing →
//! cover thumbnail generation (image or fallback) → cover grid pagination →
//! chapter layout pagination → reading-progress save & reload → offline
//! Hardcover sync queue persistence.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use quire_core::cache::{BookMeta, CoverThumb, ReadingProgress, COVER_BYTES};
use quire_core::epub::{Epub, Metadata, SliceSource};
use quire_core::grid::{self, Dir, PER_PAGE};
use quire_core::hardcover::{self, ProgressUpdate, ReadStatus, SyncQueue};
use quire_core::image_ops::{DitherMode};
use quire_core::layout::{
    LayoutConfig, LayoutHeader, Page, Paginator, HEADER_LEN,
};
use quire_core::transfer::{MpParser, TransferError, WriteSink};

// Reuse the minimal-EPUB builder from quire-core's integration-test helpers.
mod common {
    include!("../../quire-core/tests/common/mod.rs");
}

// --------------------------------------------------------------- WriteSink

/// A [`WriteSink`] implementation that streams body bytes to a file on disk.
struct FileSink {
    file: fs::File,
    path: PathBuf,
}

impl FileSink {
    fn create(dir: &Path, name: &str) -> Result<Self, TransferError> {
        let path = dir.join(name);
        let file =
            fs::File::create(&path).map_err(|_| TransferError::Sink)?;
        Ok(Self { file, path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl WriteSink for FileSink {
    fn write(&mut self, buf: &[u8]) -> Result<(), TransferError> {
        self.file.write_all(buf).map_err(|_| TransferError::Sink)
    }

    fn close(&mut self) -> Result<(), TransferError> {
        self.file.flush().map_err(|_| TransferError::Sink)
    }
}

// ------------------------------------------------------------ Upload helper

/// Build the raw multipart body for `filename` + `body`.
fn multipart_body(boundary: &str, filename: &str, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(b"--");
    v.extend_from_slice(boundary.as_bytes());
    v.extend_from_slice(b"\r\n");
    v.extend_from_slice(b"Content-Disposition: form-data; name=\"file\"; filename=\"");
    v.extend_from_slice(filename.as_bytes());
    v.extend_from_slice(b"\"\r\n");
    v.extend_from_slice(b"Content-Type: application/epub+zip\r\n");
    v.extend_from_slice(b"\r\n");
    v.extend_from_slice(body);
    v.extend_from_slice(b"\r\n--");
    v.extend_from_slice(boundary.as_bytes());
    v.extend_from_slice(b"--\r\n");
    v
}

/// Feed `data` into `parser` a few bytes at a time (chunk sizes cycle
/// through `[1, 3, 7, 13, 31]` to shake out boundary-spanning bugs).
fn feed_chunked<S: WriteSink>(parser: &mut MpParser<S>, data: &[u8]) {
    let sizes: [usize; 5] = [1, 3, 7, 13, 31];
    let mut off = 0usize;
    let mut si = 0usize;
    while off < data.len() {
        let end = (off + sizes[si]).min(data.len());
        parser.feed(&data[off..end]).expect("parser feed");
        off = end;
        si = (si + 1) % sizes.len();
    }
    parser.finish().expect("parser finish");
}

// ---------------------------------------------------------- Helper functions

/// Parse [`Metadata`] from an in-memory EPUB.
fn parse_meta(epub_bytes: &[u8]) -> Metadata {
    Epub::open(SliceSource(epub_bytes))
        .expect("open epub")
        .metadata
}

/// Compute a content-addressed hash from raw bytes (simple FNV-1a for
/// determinism — the real hash on‑device can use any algorithm).
fn hash_bytes(data: &[u8]) -> [u8; 16] {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&h.to_le_bytes());
    out[8..].copy_from_slice(&(h >> 32).to_le_bytes());
    out
}

/// Cache directory for a book under a simulated SD root.
fn cache_dir(sd: &Path, hash: &[u8; 16]) -> PathBuf {
    sd.join(".quire/cache").join(hex(hash))
}

fn hex(h: &[u8; 16]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

// ===================================================================== Tests

#[test]
fn chunked_upload_to_sd_and_index() {
    let sd = tempfile::TempDir::new().unwrap();
    let epub_bytes = common::minimal_epub();
    let boundary = "QUIRE-BOUNDARY";

    // --- Chunked upload (simulating the web-transfer screen) ---
    let mut sink = FileSink::create(sd.path(), "uploaded.epub").unwrap();
    let body = multipart_body(boundary, "test-book.epub", &epub_bytes);
    {
        let mut parser = MpParser::new(boundary.as_bytes(), &mut sink);
        feed_chunked(&mut parser, &body);
    }
    assert!(sink.path().exists(), "upload file exists");

    // --- Parse & index ---
    let file_bytes = fs::read(sink.path()).unwrap();
    assert_eq!(file_bytes.len(), epub_bytes.len(), "unchanged length");
    let epub = Epub::open(SliceSource(&file_bytes)).unwrap();

    let meta = &epub.metadata;
    assert_eq!(meta.title, "Test Book");
    assert_eq!(meta.author, "A. N. Author");
    assert!(meta.cover.as_deref().unwrap().contains("cover.png"));
    // Spine has 2 items (c1, c2; c3 is linear="no").
    assert_eq!(epub.spine.len(), 2);

    // --- Write BookMeta to cache ---
    let hash = hash_bytes(&file_bytes);
    let book_meta = BookMeta {
        hash,
        title: meta.title.clone(),
        author: meta.author.clone(),
        chapter_count: epub.spine.len() as u16,
        has_cover: meta.cover.is_some(),
    };
    let cdir = cache_dir(sd.path(), &hash);
    fs::create_dir_all(&cdir).unwrap();
    fs::write(cdir.join("meta.bin"), book_meta.encode().unwrap()).unwrap();

    // --- Read back and verify ---
    let raw = fs::read(cdir.join("meta.bin")).unwrap();
    let decoded = BookMeta::decode(&raw).unwrap();
    assert_eq!(decoded, book_meta);
}

#[test]
fn cover_thumbnail_from_image() {
    let sd = tempfile::TempDir::new().unwrap();
    let epub_bytes = common::minimal_epub();
    let hash = hash_bytes(&epub_bytes);
    let cdir = cache_dir(sd.path(), &hash);
    fs::create_dir_all(&cdir).unwrap();

    // Use a 100×150 source (2:3 ratio) so aspect-fit produces exactly 136×204.
    let (src_w, src_h) = (100usize, 150usize);
    let src = {
        let mut v = Vec::with_capacity(src_w * src_h);
        for y in 0..src_h {
            for x in 0..src_w {
                let g = ((x + y) * 255 / (src_w + src_h)) as u8;
                v.push(g);
            }
        }
        v
    };

    let dithered = quire_core::image_ops::scale_and_dither_cover(&src, src_w, src_h, DitherMode::Bayer4x4)
        .expect("scale and dither");
    assert_eq!(dithered.width, 136);
    assert_eq!(dithered.height, 204);
    assert_eq!(dithered.bits.len(), COVER_BYTES);

    // Store as CoverThumb.
    let thumb = CoverThumb::from_bits(dithered.bits.clone()).unwrap();
    fs::write(cdir.join("cover.bin"), thumb.encode()).unwrap();

    // Read back.
    let raw = fs::read(cdir.join("cover.bin")).unwrap();
    let decoded = CoverThumb::decode(&raw).unwrap();
    assert_eq!(decoded, thumb);
    // Spot-check: thumbnail should not be all-white (gradient has dark pixels).
    let black_count = thumb.bits().iter().map(|b| b.count_ones()).sum::<u32>();
    assert!(black_count > 0, "cover thumbnail should have black pixels");
}

#[test]
fn fallback_cover_when_no_image() {
    let epub_bytes = common::epub_without_cover();
    let meta = parse_meta(&epub_bytes);
    assert!(meta.cover.is_none(), "no cover declared");

    // Use the fallback cover generator.
    let fallback = grid::fallback_cover(&meta.title, &meta.author);
    // Verify it has the expected dimensions.
    assert_eq!(fallback.bits().len(), COVER_BYTES);
    // Bordered fallback cover is never all-white.
    let black = fallback.bits().iter().map(|b| b.count_ones()).sum::<u32>();
    assert!(black > 0, "fallback cover should be non-blank");
    // Deterministic: repeated call yields identical bits.
    let f2 = grid::fallback_cover(&meta.title, &meta.author);
    assert_eq!(fallback, f2);
}

#[test]
fn cover_grid_pagination() {
    // 10 books → ceil(10/9) = 2 pages.
    let total: usize = 10;
    assert_eq!(grid::page_count(total), 2);
    assert_eq!(grid::page_count(0), 1);

    // Clamping.
    assert_eq!(grid::clamp_page(10, 0), 0);
    assert_eq!(grid::clamp_page(10, 1), 1);
    assert_eq!(grid::clamp_page(10, 99), 1);

    // Page ranges.
    assert_eq!(grid::page_range(10, 0), 0..9);
    assert_eq!(grid::page_range(10, 1), 9..10);
    assert_eq!(grid::page_range(0, 0), 0..0);

    // Slot origins for PER_PAGE slots are strictly increasing.
    let mut last_y = 0;
    for s in 0..PER_PAGE {
        let (x, y) = grid::slot_origin(s);
        assert!(x < 480);
        assert!(y >= last_y);
        last_y = y;
    }

    // Arrow navigation.
    assert_eq!(grid::move_selection(0, 0, Dir::Right), 0); // empty stays 0
    assert_eq!(grid::move_selection(0, 10, Dir::Right), 1);
    assert_eq!(grid::move_selection(1, 10, Dir::Left), 0);
    assert_eq!(grid::move_selection(0, 10, Dir::Down), 3); // 3 cols
    assert_eq!(grid::move_selection(8, 10, Dir::Down), 9); // last row short
    assert_eq!(grid::move_selection(0, 10, Dir::Up), 0);     // top edge

    // page_of.
    assert_eq!(grid::page_of(0), 0);
    assert_eq!(grid::page_of(9), 1);
}

#[test]
fn layout_pagination_and_progress() {
    let sd = tempfile::TempDir::new().unwrap();
    let epub_bytes = common::minimal_epub();
    let hash = hash_bytes(&epub_bytes);
    let cdir = cache_dir(sd.path(), &hash);
    fs::create_dir_all(&cdir).unwrap();

    let mut epub = Epub::open(SliceSource(&epub_bytes)).unwrap();
    let cfg = LayoutConfig::default();
    let mut paginator = Paginator::new(cfg).unwrap();

    // Paginate both spine chapters into a cached layout file.
    let mut layout_file = vec![0u8; HEADER_LEN];
    let mut total_pages: u16 = 0;
    for i in 0..epub.spine.len() {
        let mut ch = epub.chapter(i).unwrap();
        match paginator.paginate(&mut ch, &mut |p: Page| {
            layout_file.extend_from_slice(&p.encode_record().unwrap());
        }) {
            Ok(n) => total_pages = total_pages.saturating_add(n),
            Err(e) => panic!("chapter {i}: {e:?}"),
        }
    }

    // Patch the header.
    let hdr = LayoutHeader { signature: paginator.signature(), page_count: total_pages };
    layout_file[..HEADER_LEN].copy_from_slice(&hdr.encode());

    assert!(total_pages > 4, "enough pages for progress testing");

    // Write the layout cache.
    fs::write(cdir.join("layout.bin"), &layout_file).unwrap();

    // Read back and verify.
    let raw = fs::read(cdir.join("layout.bin")).unwrap();
    let h2 = LayoutHeader::decode(&raw).unwrap();
    assert!(h2.matches(&paginator));
    assert_eq!(h2.page_count, total_pages);

    // Decode a specific page.
    let mut rest = &raw[HEADER_LEN..];
    let mut page0: Option<Page> = None;
    let mut decoded_count: u16 = 0;
    while !rest.is_empty() {
        let (p, used) = Page::decode_record(rest).unwrap();
        if page0.is_none() {
            page0 = Some(p);
        }
        rest = &rest[used..];
        decoded_count += 1;
    }
    assert_eq!(decoded_count, total_pages);
    let page0 = page0.unwrap();
    assert!(!page0.items.is_empty(), "page 0 has content");

    // --- Reading progress save & reload ---
    let progress = ReadingProgress { chapter: 1, page: 3, offset: 1234, dirty_sync: true };
    fs::write(cdir.join("progress.bin"), progress.encode()).unwrap();

    let raw = fs::read(cdir.join("progress.bin")).unwrap();
    let loaded = ReadingProgress::decode(&raw).unwrap();
    assert_eq!(loaded, progress);

    // Move to a different position and save again — overwrites old progress.
    let progress2 = ReadingProgress { chapter: 0, page: 0, offset: 0, dirty_sync: false };
    fs::write(cdir.join("progress.bin"), progress2.encode()).unwrap();
    let loaded2 = ReadingProgress::decode(&fs::read(cdir.join("progress.bin")).unwrap()).unwrap();
    assert_eq!(loaded2, progress2);
}

#[test]
fn offline_hardcover_queue_persistence() {
    let sd = tempfile::TempDir::new().unwrap();
    let queue_path = sd.path().join("sync_queue.bin");

    // Start with an empty queue.
    let mut queue = SyncQueue::new();
    assert!(queue.is_empty());
    assert_eq!(queue.len(), 0);

    // Enqueue a few updates.
    queue.push(ProgressUpdate::new(42, ReadStatus::CurrentlyReading, 17));
    queue.push(ProgressUpdate::new(7, ReadStatus::Read, 100));
    queue.push(ProgressUpdate::new(99, ReadStatus::WantToRead, 0));
    assert_eq!(queue.len(), 3);

    // Duplicate book overwrites the earlier entry (most recent wins).
    queue.push(ProgressUpdate::new(42, ReadStatus::Read, 95));
    assert_eq!(queue.len(), 3);
    let u42 = queue.pending().iter().find(|u| u.book_id == 42).unwrap();
    assert_eq!(u42.status, ReadStatus::Read);
    assert_eq!(u42.percent, 95);

    // Persist to SD.
    queue.save(&queue_path).unwrap();
    assert!(queue_path.exists());

    // Load back.
    let loaded = SyncQueue::load(&queue_path).unwrap();
    assert_eq!(loaded, queue);

    // load_or_default on a missing file yields an empty queue.
    let missing = sd.path().join("nonexistent.bin");
    let defaulted = SyncQueue::load_or_default(&missing);
    assert!(defaulted.is_empty());
}

#[test]
fn max_queue_entries_enforced() {
    let mut queue = SyncQueue::new();
    for i in 0..(hardcover::MAX_QUEUE_ENTRIES + 5) {
        queue.push(ProgressUpdate::new(i as u64, ReadStatus::CurrentlyReading, 10));
    }
    assert_eq!(queue.len(), hardcover::MAX_QUEUE_ENTRIES);
    // The oldest books were dropped.
    assert!(queue.pending().iter().all(|u| u.book_id >= 5));
}

#[test]
fn queue_encode_errors_on_wrong_version() {
    let valid = SyncQueue::new();
    let bytes = valid.encode();
    // Corrupt the version byte.
    let mut bad = bytes.clone();
    bad[0] = 255;
    assert!(SyncQueue::decode(&bad).is_err());
}

#[test]
fn transfer_sink_rejects_non_epub() {
    let sd = tempfile::TempDir::new().unwrap();
    let mut sink = FileSink::create(sd.path(), "out.txt").unwrap();
    let body = multipart_body("BOUND", "readme.txt", b"hello");
    let mut parser = MpParser::new(b"BOUND", &mut sink);
    // Feed byte by byte. The public `feed` method converts inner errors to BadRequest.
    let mut off = 0;
    let mut err = None;
    while off < body.len() {
        match parser.feed(&body[off..off + 1]) {
            Ok(()) => {}
            Err(e) => {
                err = Some(e);
                break;
            }
        }
        off += 1;
    }
    assert_eq!(err, Some(TransferError::BadRequest));
    // The sink should have received nothing.
    assert!(fs::read(sink.path()).unwrap().is_empty());
}

#[test]
fn parse_with_std_source() {
    // Verify StdSource works for file-backed reading.
    let sd = tempfile::TempDir::new().unwrap();
    let epub_path = sd.path().join("book.epub");
    fs::write(&epub_path, common::minimal_epub()).unwrap();

    let file = fs::File::open(&epub_path).unwrap();
    let src = quire_core::epub::StdSource::new(file).unwrap();
    let epub = Epub::open(src).unwrap();
    assert_eq!(epub.metadata.title, "Test Book");
}

#[test]
fn progress_dirty_sync_flag_persists() {
    let sd = tempfile::TempDir::new().unwrap();
    let p = ReadingProgress { chapter: 0, page: 1, offset: 42, dirty_sync: true };
    let path = sd.path().join("prog.bin");
    fs::write(&path, p.encode()).unwrap();

    let p2 = ReadingProgress::decode(&fs::read(&path).unwrap()).unwrap();
    assert!(p2.dirty_sync);

    // Clear it.
    let p3 = ReadingProgress { dirty_sync: false, ..p };
    fs::write(&path, p3.encode()).unwrap();
    let p4 = ReadingProgress::decode(&fs::read(&path).unwrap()).unwrap();
    assert!(!p4.dirty_sync);
}

#[test]
fn upload_empty_body() {
    let sd = tempfile::TempDir::new().unwrap();
    let mut sink = FileSink::create(sd.path(), "empty.epub").unwrap();
    let body = multipart_body("BND", "e.epub", &[]);
    let mut parser = MpParser::new(b"BND", &mut sink);
    feed_chunked(&mut parser, &body);
    let written = fs::read(sink.path()).unwrap();
    assert!(written.is_empty());
}