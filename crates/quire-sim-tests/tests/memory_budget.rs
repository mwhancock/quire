//! Peak-heap budgets for the ESP32-C3 hotspots (VERIFICATION.md MEM-H*).
//!
//! A counting global allocator measures the peak bytes live *above the
//! baseline* while a closure runs, per thread (so parallel tests don't
//! interfere). Inputs are built before measuring: on the device they would
//! be SD-backed or static, not heap.
//!
//! Host `usize`/pointer sizes are 2x the RISC-V target's, so host figures
//! over-estimate struct/Vec-of-String overhead. Pixel buffers match 1:1.
//! Run with `--nocapture` to print the measured table.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use quire_core::cache::CoverThumb;
use quire_core::epub::{Epub, SliceSource};
use quire_core::grid;
use quire_core::hardcover::{
    parse_book_lookup, parse_progress_response, progress_request, ProgressUpdate, ReadStatus,
    SyncQueue, MAX_QUEUE_ENTRIES,
};
use quire_core::image_ops::{self, DitherMode};
use quire_core::layout::{LayoutConfig, Paginator};
use quire_core::transfer::{MpParser, TransferError, WriteSink};
use support::{common, multipart_body, rich_epub, TCP_CHUNK};

// --------------------------------------------------------------- Allocator

struct Counting;

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static CUR: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn track(delta: isize) {
    let _ = ON.try_with(|on| {
        if on.get() {
            CUR.with(|c| {
                let v = c.get() + delta;
                c.set(v);
                PEAK.with(|p| p.set(p.get().max(v)));
            });
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            track(l.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        track(-(l.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            track(new as isize - l.size() as isize);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Peak heap bytes held while `f` runs (its return value is kept alive
/// until after measurement ends, so it counts).
fn peak<R>(f: impl FnOnce() -> R) -> (usize, R) {
    CUR.with(|c| c.set(0));
    PEAK.with(|p| p.set(0));
    ON.with(|o| o.set(true));
    let r = f();
    ON.with(|o| o.set(false));
    (PEAK.with(|p| p.get()).max(0) as usize, r)
}

const KB: usize = 1024;

fn check(id: &str, what: &str, bytes: usize, budget: usize) {
    println!("{id:<8} {what:<44} peak={:>7} B  budget={:>7} B", bytes, budget);
    assert!(bytes <= budget, "{id} {what}: peak {bytes} B exceeds budget {budget} B");
}

fn gray(w: usize, h: usize) -> Vec<u8> {
    (0..w * h).map(|i| (i % 251) as u8).collect()
}

/// Discards everything; counts bytes.
struct NullSink(u64);
impl WriteSink for NullSink {
    fn write(&mut self, b: &[u8]) -> Result<(), TransferError> {
        self.0 += b.len() as u64;
        Ok(())
    }
    fn close(&mut self) -> Result<(), TransferError> {
        Ok(())
    }
}

// Budgets. Device DRAM is ~313 KB usable; ~50 KB is static (48 KB of it the
// framebuffer). With Wi-Fi off a single reading-path operation must stay
// well under the remaining stack + heap; with Wi-Fi on, the radio stack
// takes most of the heap, so transfer/sync paths get a small fixed budget.
const READING_OP_BUDGET: usize = 64 * KB;
const WIFI_PATH_BUDGET: usize = 8 * KB;

// ------------------------------------------------------------ Image paths

const COVER_BUDGET: usize = 48 * KB;

fn cover_peak(dither: DitherMode) -> usize {
    let src = gray(600, 900);
    let (b, img) = peak(|| image_ops::scale_and_dither_cover(&src, 600, 900, dither).unwrap());
    drop(img);
    b
}

#[test]
fn mem_h1_cover_thumbnail_pipeline() {
    for (name, d) in [("threshold", DitherMode::Threshold), ("bayer4x4", DitherMode::Bayer4x4)] {
        check("MEM-H1", &format!("cover 600x900 -> 136x204 {name} (excl. src)"), cover_peak(d), COVER_BUDGET);
    }
}

#[test]
#[ignore = "F6: Floyd-Steinberg copies the whole scaled frame into an i16 error buffer"]
fn mem_h1_cover_thumbnail_floyd_steinberg() {
    let b = cover_peak(DitherMode::FloydSteinberg);
    check("MEM-H1", "cover 600x900 -> 136x204 floyd (excl. src)", b, COVER_BUDGET);
}

#[test]
fn mem_h1b_decoded_source_must_fit_before_scaling() {
    // scale_and_dither needs the *whole* decoded grayscale source in RAM.
    // This is the real limit on cover/inline image size on device (F2).
    let worst_src = 600 * 900;
    println!("MEM-H1b  decoded 600x900 gray source alone        = {worst_src} B");
    assert!(worst_src > READING_OP_BUDGET, "documented: typical covers exceed the budget");
}

#[test]
#[ignore = "F2: full-page inline image scaling allocates the whole scaled gray frame"]
fn mem_h2_inline_image_full_page() {
    let c = LayoutConfig::default();
    let (bw, bh) = (c.content_w() as usize, c.content_h() as usize);
    let src = gray(1200, 1600);
    let (b, img) = peak(|| {
        image_ops::scale_and_dither(&src, 1200, 1600, bw, bh, DitherMode::FloydSteinberg).unwrap()
    });
    drop(img);
    check("MEM-H2", "inline 1200x1600 -> content box (excl. src)", b, READING_OP_BUDGET);
}

#[test]
#[ignore = "F2: scaling allocates the whole scaled gray frame (432x324 = 140 KB before dithering)"]
fn mem_h2b_inline_image_half_page() {
    let src = gray(800, 600);
    let (b, img) = peak(|| image_ops::scale_and_dither(&src, 800, 600, 432, 324, DitherMode::Bayer4x4).unwrap());
    drop(img);
    check("MEM-H2b", "inline 800x600 -> 432x324 bayer (excl. src)", b, READING_OP_BUDGET);
}

// --------------------------------------------------------------- Grid

#[test]
fn mem_h3_fallback_cover() {
    let (b, c) = peak(|| grid::fallback_cover("A Rather Long Title For Wrapping Tests", "Some Author"));
    drop(c);
    check("MEM-H3", "fallback_cover", b, 8 * KB);
}

#[test]
fn mem_h4_grid_page_streams_one_thumbnail_at_a_time() {
    let encoded: Vec<Vec<u8>> = (0..grid::PER_PAGE)
        .map(|i| grid::fallback_cover(&format!("Book {i}"), "Author").encode())
        .collect();
    // Blit each decoded thumbnail into a (static, on device) framebuffer.
    let mut fb = vec![0u8; 480 * 800 / 8];
    let (b, ()) = peak(|| {
        for (slot, bytes) in encoded.iter().enumerate() {
            let t = CoverThumb::decode(bytes).unwrap();
            let (ox, oy) = grid::slot_origin(slot);
            for y in 0..quire_core::cache::COVER_H {
                for x in 0..quire_core::cache::COVER_W {
                    if t.get(x, y) {
                        let (px, py) = (ox + x, oy + y);
                        fb[py * 60 + px / 8] |= 0x80 >> (px % 8);
                    }
                }
            }
        }
    });
    check("MEM-H4", "grid page, 9 thumbnails decoded sequentially", b, 8 * KB);
}

// ----------------------------------------------------------- EPUB + layout

fn paginate_all(epub_bytes: &[u8]) -> u32 {
    let mut epub = Epub::open(SliceSource(epub_bytes)).unwrap();
    let mut pager = Paginator::new(LayoutConfig::default()).unwrap();
    let mut pages = 0u32;
    for i in 0..epub.spine.len() {
        let mut ch = epub.chapter(i).unwrap();
        pages += pager.paginate(&mut ch, &mut |_p| {}).unwrap() as u32;
    }
    pages
}

#[test]
fn mem_h5_epub_open_and_paginate() {
    let book = rich_epub("Memory", 1);
    let (b, pages) = peak(|| paginate_all(&book));
    assert!(pages > 10);
    check("MEM-H5", "EPUB open + paginate 3 chapters", b, READING_OP_BUDGET);
}

#[test]
fn mem_h5b_pagination_peak_is_independent_of_chapter_length() {
    let chapter = |paras: usize| {
        let mut s = String::from("<html><body>");
        for i in 0..paras {
            s.push_str(&format!("<p>Paragraph {i} of a long chapter with ordinary prose length.</p>"));
        }
        s + "</body></html>"
    };
    let book = |paras: usize| {
        let opf = r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>T</dc:title></metadata><manifest><item id="c" href="c.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#;
        let container = r#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"#;
        common::zip(&[
            ("mimetype", b"application/epub+zip", false),
            ("META-INF/container.xml", container.as_bytes(), true),
            ("content.opf", opf.as_bytes(), true),
            ("c.xhtml", chapter(paras).as_bytes(), true),
        ])
    };
    let (small, big) = (book(50), book(2000));
    let (b1, p1) = peak(|| paginate_all(&small));
    let (b2, p2) = peak(|| paginate_all(&big));
    println!("MEM-H5b  {p1} pages -> {b1} B, {p2} pages -> {b2} B");
    assert!(p2 > 20 * p1.max(1) / 2, "big chapter really is bigger");
    assert!(b2 <= b1 + b1 / 4 + 4 * KB, "peak grew with chapter length: {b1} -> {b2}");
    check("MEM-H5b", "paginate 2000-paragraph chapter", b2, READING_OP_BUDGET);
}

/// Manifest and spine are held as `Vec<String>` during `Epub::open`.
fn spine_book(n: usize) -> Vec<u8> {
    let mut manifest = String::new();
    let mut spine = String::new();
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..n {
        manifest.push_str(&format!(r#"<item id="c{i}" href="text/chapter_{i:04}.xhtml" media-type="application/xhtml+xml"/>"#));
        spine.push_str(&format!(r#"<itemref idref="c{i}"/>"#));
        entries.push((format!("OEBPS/text/chapter_{i:04}.xhtml"), b"<html><body><p>x</p></body></html>".to_vec()));
    }
    let opf = format!(r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Spine</dc:title></metadata><manifest>{manifest}</manifest><spine>{spine}</spine></package>"#);
    let container = r#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#;
    let mut z: Vec<(&str, &[u8], bool)> = vec![
        ("mimetype", b"application/epub+zip", false),
        ("META-INF/container.xml", container.as_bytes(), true),
        ("OEBPS/content.opf", opf.as_bytes(), true),
    ];
    z.extend(entries.iter().map(|(n, d)| (n.as_str(), d.as_slice(), true)));
    common::zip(&z)
}

fn open_peak(n: usize) -> usize {
    let book = spine_book(n);
    let (b, epub) = peak(|| Epub::open(SliceSource(&book)).unwrap());
    assert_eq!(epub.spine.len(), n);
    b
}

#[test]
fn mem_h6_epub_open_typical_spine() {
    check("MEM-H6", "Epub::open, 100-item spine (host ptrs)", open_peak(100), READING_OP_BUDGET);
}

#[test]
#[ignore = "F7: Epub::open holds every manifest/spine entry as owned Strings"]
fn mem_h6b_epub_open_large_spine() {
    check("MEM-H6b", "Epub::open, 300-item spine (host ptrs)", open_peak(300), READING_OP_BUDGET);
}

// ------------------------------------------------------- Wi-Fi session paths

#[test]
fn mem_h7_multipart_upload_peak_is_independent_of_upload_size() {
    let mut results = Vec::new();
    for size in [64 * KB, 1024 * KB] {
        let payload: Vec<u8> = (0..size).map(|i| (i * 31 % 256) as u8).collect();
        let body = multipart_body("----QuireBoundaryXYZ", "big.epub", &payload);
        let mut sink = NullSink(0);
        let (b, ()) = peak(|| {
            let mut p = MpParser::new(b"----QuireBoundaryXYZ", &mut sink);
            for c in body.chunks(TCP_CHUNK) {
                p.feed(c).unwrap();
            }
            assert!(p.is_done());
        });
        assert_eq!(sink.0, size as u64);
        results.push(b);
        check("MEM-H7", &format!("multipart stream {} KB in TCP chunks", size / KB), b, WIFI_PATH_BUDGET);
    }
    assert!(results[1] <= results[0] + 256, "peak grew with upload size: {results:?}");
}

#[test]
fn mem_h8_hardcover_request_response_and_queue() {
    let resp = r#"{"data":{"update_user_book":{"id":42,"progress":63,"status_id":2}}}"#;
    let lookup = r#"{"data":{"books":[{"id":314,"title":"Dune","author_name":"Frank Herbert"}]}}"#;
    let (b, ()) = peak(|| {
        let mut q = SyncQueue::new();
        for id in 0..MAX_QUEUE_ENTRIES as u64 {
            q.push(ProgressUpdate::new(id, ReadStatus::CurrentlyReading, 50));
        }
        let body = progress_request(&q.pending()[0]).body();
        assert!(body.len() < 1024);
        parse_progress_response(resp).unwrap();
        parse_book_lookup(lookup).unwrap();
        let enc = q.encode();
        SyncQueue::decode(&enc).unwrap();
    });
    check("MEM-H8", "Hardcover build+parse+queue(16) (host ptrs)", b, WIFI_PATH_BUDGET);
}
