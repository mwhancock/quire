//! Cover thumbnails made from whole EPUBs.

mod support;

use quire_core::epub::SliceSource;
use quire_core::grid::fallback_cover;
use quire_core::thumbs;
use support::common;

const JPEG: &[u8] = include_bytes!("../../quire-core/tests/assets/split_gray.jpg");

fn book(cover: Option<(&str, &[u8])>) -> Vec<u8> {
    let meta = cover.map_or("", |_| r#"<meta name="cover" content="c"/>"#);
    let href = cover.map_or("none.jpg", |c| c.0);
    let opf = format!(
        r#"<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Title</dc:title>
<dc:creator>Author</dc:creator>{meta}</metadata>
<manifest><item id="c" href="{href}" media-type="image/jpeg"/>
<item id="t" href="t.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine><itemref idref="t"/></spine></package>"#
    );
    let container = r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
<rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#;
    let mut entries = vec![
        ("META-INF/container.xml", container.as_bytes(), true),
        ("c.opf", opf.as_bytes(), true),
        ("t.xhtml", b"<html/>".as_slice(), true),
    ];
    if let Some((name, data)) = cover {
        entries.push((name, data, false));
    }
    common::zip(&entries)
}

#[test]
fn uses_the_cover_picture_when_there_is_one() {
    let data = book(Some(("c.jpg", JPEG)));
    let thumb = thumbs::make(SliceSource(&data), &mut || true)
        .unwrap()
        .unwrap();
    // 64x48 is centred, not enlarged: left half black, right half white.
    let (x, y) = ((136 - 64) / 2, 204 / 2);
    assert!(thumb.get(x + 2, y));
    assert!(!thumb.get(x + 60, y));
    assert!(!thumb.get(2, 2));
}

#[test]
fn stopping_at_any_read_yields_nothing_rather_than_a_wrong_cover() {
    let data = book(Some(("c.jpg", JPEG)));
    let whole = thumbs::make(SliceSource(&data), &mut || true).unwrap();
    for allowed in 0.. {
        let mut reads = 0;
        let made = thumbs::make(SliceSource(&data), &mut || {
            reads += 1;
            reads <= allowed
        })
        .unwrap();
        if made.is_some() {
            assert!(made == whole);
            assert!(allowed > 5, "several chances to stop: {allowed}");
            break;
        }
    }
}

#[test]
fn falls_back_to_title_and_author() {
    let expected = fallback_cover("Title", "Author");
    for cover in [
        None,
        Some(("c.png", b"\x89PNG".as_slice())),
        Some(("c.jpg", b"not a jpeg".as_slice())),
    ] {
        let data = book(cover);
        let thumb = thumbs::make(SliceSource(&data), &mut || true).unwrap();
        assert!(thumb == Some(expected.clone()), "{cover:?}");
    }
    assert!(thumbs::make(SliceSource(b"junk"), &mut || true).is_err());
}

#[test]
fn a_cached_thumbnail_only_matches_its_own_book() {
    let thumb = fallback_cover("A", "B");
    let record = thumbs::encode("DIR/BOOK.EPU", 123, &thumb);
    assert!(thumbs::decode(&record, "DIR/BOOK.EPU", 123) == Some(thumb));
    assert!(thumbs::decode(&record, "DIR/BOOK.EPU", 124).is_none());
    assert!(thumbs::decode(&record, "DIR/OTHER.EPU", 123).is_none());
    for cut in [0, 4, 8, record.len() - 1] {
        assert!(thumbs::decode(&record[..cut], "DIR/BOOK.EPU", 123).is_none());
    }
    let name = thumbs::file_name("DIR/BOOK.EPU", 123);
    assert_eq!(name.len(), 12);
    assert_ne!(name, thumbs::file_name("DIR/BOOK.EPU", 124));
}
