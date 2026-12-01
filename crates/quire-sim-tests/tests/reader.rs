//! The sliding page window over whole multi-chapter books.

mod support;

use quire_core::epub::{Epub, SliceSource};
use quire_core::layout::{LayoutConfig, Page, Paginator};
use quire_core::reader::{Reader, AHEAD, BEHIND};
use quire_core::text::MonoMetrics;
use support::{common, rich_epub};

type Trail = Vec<(usize, usize, Page)>;

/// A short text area, so chapters outgrow the window.
fn short_pages() -> LayoutConfig {
    LayoutConfig {
        margin_top: 300,
        margin_bottom: 300,
        ..LayoutConfig::default()
    }
}

fn open(book: &[u8]) -> Epub<SliceSource<'_>> {
    Epub::open(SliceSource(book)).unwrap()
}

fn here(r: &Reader<SliceSource>) -> (usize, usize, Page) {
    (r.chapter(), r.page(), r.current().unwrap().clone())
}

/// Every page of the book, paginated chapter by chapter without a window.
fn all_pages(book: &[u8], cfg: LayoutConfig) -> Trail {
    let mut epub = open(book);
    let mut pager = Paginator::with_metrics(cfg, MonoMetrics).unwrap();
    let mut out = Vec::new();
    for chapter in 0..epub.spine.len() {
        let mut index = 0;
        let mut tokens = epub.chapter(chapter).unwrap();
        pager
            .paginate(&mut tokens, &mut |p| {
                out.push((chapter, index, p));
                index += 1;
            })
            .unwrap();
    }
    out
}

#[test]
fn forward_never_reloads_and_back_retraces_every_page() {
    let book = rich_epub("Reader", 1);
    let cfg = short_pages();
    let expected = all_pages(&book, cfg);
    assert!(expected.len() > 3 * (BEHIND + AHEAD));

    // With and without background filling between turns.
    for idle in [false, true] {
        let mut r = Reader::new(open(&book), cfg).unwrap();
        assert!(!r.back().unwrap());
        let mut trail = vec![here(&r)];
        loop {
            if idle {
                while r.work() {}
                let left = expected.len() - trail.len();
                assert!(r.ahead() >= AHEAD.min(left), "{} of {left}", r.ahead());
                assert!(r.ahead() <= AHEAD + 2, "bounded: {}", r.ahead());
            }
            if !r.forward().unwrap() {
                break;
            }
            trail.push(here(&r));
        }
        assert_eq!(trail, expected);
        assert_eq!(r.reloads(), 1, "reading forward only streams");

        for page in expected.iter().rev().skip(1) {
            assert!(r.back().unwrap());
            assert_eq!(&here(&r), page);
        }
        assert!(!r.back().unwrap());
        assert_eq!(here(&r), expected[0]);
    }
}

#[test]
fn work_crosses_into_the_next_chapter_before_the_reader_does() {
    let book = rich_epub("Ahead", 3);
    let cfg = short_pages();
    let expected = all_pages(&book, cfg);
    let first_of_next = expected.iter().position(|p| p.0 == 1).unwrap();

    let mut r = Reader::new(open(&book), cfg).unwrap();
    while r.work() {}
    assert!(first_of_next > AHEAD + 1);
    assert_eq!(r.page_count(), None, "chapter 0 not finished yet");
    for _ in 0..first_of_next - 3 {
        while r.work() {}
        assert!(r.forward().unwrap());
    }
    assert_eq!(r.chapter(), 0);
    while r.work() {}
    assert_eq!(r.page_count(), Some(first_of_next));
    // Pages of chapter 1 are already waiting: turning needs no more work.
    for _ in 0..AHEAD {
        assert!(r.forward().unwrap());
    }
    assert_eq!(r.chapter(), 1);
    assert_eq!(r.reloads(), 1);
}

#[test]
fn turning_back_and_forth_around_the_window_stays_consistent() {
    let book = rich_epub("Wander", 4);
    let cfg = short_pages();
    let expected = all_pages(&book, cfg);
    let mut r = Reader::new(open(&book), cfg).unwrap();
    let mut at = 0usize;
    // Deterministic walk with runs longer than the window.
    let mut seed = 7u32;
    for _ in 0..200 {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        let forward = (seed >> 16) % 5 < 3;
        for _ in 0..(seed >> 8) % 14 {
            let moved = if forward { r.forward() } else { r.back() }.unwrap();
            let can = if forward { at + 1 < expected.len() } else { at > 0 };
            assert_eq!(moved, can, "at {at}");
            if moved {
                at = if forward { at + 1 } else { at - 1 };
            }
            if seed & 1 == 0 {
                r.work();
            }
            assert_eq!(here(&r), expected[at]);
        }
    }
}

#[test]
fn empty_chapters_are_skipped_both_ways() {
    let page = |text: &str| {
        format!("<html xmlns=\"http://www.w3.org/1999/xhtml\"><body>{text}</body></html>")
    };
    let (empty, full) = (page(""), page("<p>words</p>"));
    let opf = r#"<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
<metadata/>
<manifest>
<item id="e" href="e.xhtml" media-type="application/xhtml+xml"/>
<item id="f" href="f.xhtml" media-type="application/xhtml+xml"/>
</manifest>
<spine><itemref idref="e"/><itemref idref="f"/><itemref idref="e"/><itemref idref="e"/>
<itemref idref="f"/><itemref idref="e"/></spine>
</package>"#;
    let container = r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#;
    let book = common::zip(&[
        ("META-INF/container.xml", container.as_bytes(), true),
        ("c.opf", opf.as_bytes(), true),
        ("e.xhtml", empty.as_bytes(), true),
        ("f.xhtml", full.as_bytes(), true),
    ]);

    let mut r = Reader::new(open(&book), LayoutConfig::default()).unwrap();
    assert_eq!(r.chapter(), 1);
    assert!(!r.back().unwrap());
    assert_eq!(r.chapter(), 1);
    assert!(r.forward().unwrap());
    assert_eq!(r.chapter(), 4);
    assert!(!r.forward().unwrap());
    assert_eq!(r.chapter(), 4);
    assert!(r.back().unwrap());
    assert_eq!(r.chapter(), 1);
}

#[test]
fn reopening_at_any_saved_position_shows_the_same_page() {
    let book = rich_epub("Resume", 2);
    for cfg in [LayoutConfig::default(), short_pages()] {
        for (chapter, page, content) in all_pages(&book, cfg) {
            let r = Reader::resume(open(&book), cfg, chapter, page, content.start_offset).unwrap();
            assert_eq!(here(&r), (chapter, page, content));
        }
    }
    // A chapter that no longer exists starts the book over.
    let gone = Reader::resume(open(&book), LayoutConfig::default(), 99, 0, 0).unwrap();
    assert_eq!((gone.chapter(), gone.page()), (0, 0));
}

#[test]
fn a_changed_layout_resumes_at_the_saved_text() {
    let book = rich_epub("Relayout", 5);
    let (old, new) = (short_pages(), LayoutConfig::default());
    for (chapter, page, content) in all_pages(&book, old) {
        let offset = content.start_offset;
        let r = Reader::resume(open(&book), new, chapter, page, offset).unwrap();
        let expected = all_pages(&book, new)
            .into_iter()
            .filter(|p| p.0 == chapter && p.2.start_offset <= offset)
            .last()
            .unwrap();
        assert!(here(&r).2.start_offset <= offset);
        // Either the exact page number matched, or the last page at/before.
        if here(&r).1 != page {
            assert_eq!(here(&r), expected);
        }
    }
}

#[test]
fn a_picture_gets_a_slot_matching_its_real_shape() {
    use quire_core::layout::PageItem;
    use quire_core::picture::{draw_jpeg, Tones};
    const JPEG: &[u8] = include_bytes!("../../quire-core/tests/assets/split_gray.jpg");

    let opf = r#"<package xmlns="http://www.idpf.org/2007/opf" version="2.0"><metadata/>
<manifest><item id="c" href="t/c.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine><itemref idref="c"/></spine></package>"#;
    let container = r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#;
    // The markup lies about the size.
    let chapter = r#"<html xmlns="http://www.w3.org/1999/xhtml"><body>
<img src="../i/p.jpg" width="400" height="400"/></body></html>"#;
    for deflated in [false, true] {
        let book = common::zip(&[
            ("META-INF/container.xml", container.as_bytes(), true),
            ("c.opf", opf.as_bytes(), true),
            ("t/c.xhtml", chapter.as_bytes(), true),
            ("i/p.jpg", JPEG, deflated),
        ]);
        let mut r = Reader::new(open(&book), LayoutConfig::default()).unwrap();
        let page = r.current().unwrap().clone();
        let [PageItem::Image { w, h, path, .. }] = &page.items[..] else {
            panic!("{page:?}");
        };
        assert_eq!((*w, *h), (64, 48));

        assert_eq!(r.epub().is_deflated(path).unwrap(), deflated);
        let mut pixels = 0;
        let entry = r.epub().open_entry(path).unwrap();
        draw_jpeg(entry, *w, *h, Tones::Two, &mut |_, _, _| pixels += 1).unwrap();
        assert_eq!(pixels, 64 * 48);
    }
}
