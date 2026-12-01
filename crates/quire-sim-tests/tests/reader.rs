//! Turning through a whole multi-chapter book and back again.

mod support;

use quire_core::epub::{Epub, SliceSource};
use quire_core::layout::{LayoutConfig, Page};
use quire_core::reader::Reader;
use support::rich_epub;

#[test]
fn forward_to_the_end_and_back_retraces_every_page() {
    let book = rich_epub("Reader", 1);
    let epub = Epub::open(SliceSource(&book)).unwrap();
    // A short text area, so chapters outgrow the pages held at once.
    let cfg = LayoutConfig {
        margin_top: 300,
        margin_bottom: 300,
        ..LayoutConfig::default()
    };
    let mut r = Reader::new(epub, cfg).unwrap();

    let here = |r: &Reader<SliceSource>| -> (usize, usize, Page) {
        (r.chapter(), r.page(), r.current().unwrap().clone())
    };
    assert_eq!((r.chapter(), r.page()), (0, 0));
    assert!(!r.back().unwrap());

    let mut trail = vec![here(&r)];
    while r.forward().unwrap() {
        trail.push(here(&r));
    }
    // 3 chapters, each longer than the pages held at once.
    assert_eq!(trail.last().unwrap().0, 2);
    assert!(r.page_count() > 13, "{}", r.page_count());
    assert_eq!(trail.last().unwrap(), &here(&r), "end of book is stable");

    for expected in trail.iter().rev().skip(1) {
        assert!(r.back().unwrap());
        assert_eq!(&here(&r), expected);
    }
    assert!(!r.back().unwrap());
    assert_eq!(&here(&r), &trail[0]);
}

#[test]
fn reopening_at_any_saved_position_shows_the_same_page() {
    let book = rich_epub("Resume", 2);
    let cfg = LayoutConfig::default();
    let open = || Epub::open(SliceSource(&book)).unwrap();
    let mut r = Reader::new(open(), cfg).unwrap();
    loop {
        let (chapter, page, offset) = r.position().unwrap();
        let again = Reader::resume(open(), cfg, chapter, page, offset).unwrap();
        assert_eq!(again.position(), r.position());
        assert_eq!(again.current(), r.current());
        if !r.forward().unwrap() {
            break;
        }
    }
    // A chapter that no longer exists starts the book over.
    let gone = Reader::resume(open(), cfg, 99, 0, 0).unwrap();
    assert_eq!((gone.chapter(), gone.page()), (0, 0));
}
