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
