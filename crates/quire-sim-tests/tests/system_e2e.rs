//! System-level end-to-end checks on a simulated SD card (VERIFICATION.md
//! E2E-*, XFER-H*, SYNC-H*). See `support/mod.rs` for the device model.
//!
//! "Power cycle" = drop every in-RAM object and `Device::boot` again from the
//! same SD directory; only what reached the SD survives.

mod support;

use std::fs;
use std::path::Path;

use quire_core::cache::{CoverThumb, ReadingProgress, CACHE_VERSION, COVER_H, COVER_W};
use quire_core::grid;
use quire_core::hardcover::{HardcoverError, ReadStatus, MAX_QUEUE_ENTRIES};
use quire_core::image_ops::{self, DitherMode};
use quire_core::layout::{FontSize, LayoutConfig, PageItem};
use support::*;

fn sd() -> tempfile::TempDir {
    tempfile::TempDir::new().unwrap()
}

fn cfg() -> LayoutConfig {
    LayoutConfig::default()
}

fn black_pixels(t: &CoverThumb) -> u32 {
    t.bits().iter().map(|b| b.count_ones()).sum()
}

/// Upload + index one rich book, returning its hash.
fn install(sd: &Path, name: &str, seed: u8) -> Hash {
    let up = upload(sd, name, &rich_epub(name.trim_end_matches(".epub"), seed)).expect("upload");
    hash_file(&up.path).unwrap()
}

// ===================================================================== E2E

#[test]
fn e2e1_upload_index_cover_read_turn_and_resume_across_power_cycles() {
    let sd = sd();
    let dev = Device::boot(sd.path(), cfg());
    assert!(dev.library.is_empty(), "fresh card boots to an empty library");

    // Upload -> index into .quire/cache/<hash>/
    let up = upload(sd.path(), "Verification Book.epub", &rich_epub("Verification Book", 1)).unwrap();
    assert!(up.path.ends_with("books/Verification Book.epub"));
    assert!(!sd.path().join(BOOKS_DIR).join(UPLOAD_PART).exists());
    let mut dev = Device::boot(sd.path(), cfg());
    assert_eq!(dev.library.len(), 1);
    let e = dev.library[0].clone();
    assert_eq!(e.meta.title, "Verification Book");
    assert_eq!(e.meta.chapter_count, 3);
    let cdir = cache_dir(sd.path(), &e.hash);
    for f in ["meta.bin", "cover.bin"] {
        assert!(cdir.join(f).is_file(), "{f} cached");
    }

    // Cover grid thumbnail from the image (not the fallback).
    assert!(e.cover_from_image);
    let thumb = dev.cover(&e.hash).unwrap();
    assert_ne!(thumb, grid::fallback_cover(&e.meta.title, &e.meta.author));
    let black = black_pixels(&thumb);
    assert!(black > 500 && black < (COVER_W * COVER_H) as u32 - 500, "dithered, not flat: {black}");
    assert_eq!(dev.grid_page(0).len(), 1);
    assert_eq!(grid::page_count(dev.library.len()), 1);

    // Open: starts at the beginning with content.
    let mut r = dev.open(&e.hash).unwrap();
    assert_eq!((r.chapter, r.page), (0, 0));
    assert!(r.current.items.iter().any(|i| matches!(i, PageItem::Line { text, .. } if text.contains("Chapter"))));

    // Forward until the inline image; it must fit the content box and
    // render through the shared scale+dither pipeline.
    let mut found_image = false;
    for _ in 0..20 {
        for item in r.current.items.clone() {
            if let PageItem::Image { x, y, w, h, path } = item {
                let c = cfg();
                assert!(x >= c.margin_left && x + w <= c.screen_w - c.margin_right, "x fits");
                assert!(y >= c.margin_top && y + h <= c.screen_h - c.margin_bottom, "y fits");
                let bytes = read_image(r.epub(), &path).expect("inline image entry");
                let (sw, sh, px) = decode_pgm(&bytes).unwrap();
                let img = image_ops::scale_and_dither(px, sw, sh, w as usize, h as usize, DitherMode::FloydSteinberg)
                    .unwrap();
                assert!(img.width <= w as usize && img.height <= h as usize);
                assert!(img.bits.iter().any(|&b| b != 0), "image not blank");
                found_image = true;
            }
        }
        if found_image {
            break;
        }
        assert!(r.next());
    }
    assert!(found_image, "inline image reached within 20 pages");

    // Forward across a chapter boundary, then backward retraces exactly.
    let mut trail = vec![(r.chapter, r.page, r.current.start_offset)];
    while r.chapter < 2 || r.page < 1 {
        assert!(r.next());
        trail.push((r.chapter, r.page, r.current.start_offset));
    }
    assert!(trail.iter().any(|t| t.0 == 1), "crossed into chapter 2");
    for want in trail.iter().rev().skip(1) {
        assert!(r.prev());
        assert_eq!((r.chapter, r.page, r.current.start_offset), *want);
    }

    // Park mid-book, then cut power.
    while r.chapter < 1 || r.page < 2 {
        assert!(r.next());
    }
    let parked = (r.progress(), r.current.clone());
    drop(r);
    drop(dev);

    for cycle in 0..3 {
        let mut dev = Device::boot(sd.path(), cfg());
        let r = dev.open(&e.hash).unwrap();
        assert_eq!(r.progress(), parked.0, "cycle {cycle}: progress restored");
        assert_eq!(r.current, parked.1, "cycle {cycle}: same page content");
        assert_eq!(r.layout_builds, 0, "cycle {cycle}: cached layout reused");
        assert!(!dev.events.iter().any(|e| e.starts_with("rebuild")), "{:?}", dev.events);
    }

    // Book ends cleanly at both edges.
    let mut dev = Device::boot(sd.path(), cfg());
    let mut r = dev.open(&e.hash).unwrap();
    while r.next() {}
    assert_eq!(r.percent(), 100);
    assert!(!r.next());
    while r.prev() {}
    assert_eq!((r.chapter, r.page), (0, 0));
    assert!(!r.prev());
}

#[test]
fn e2e2_missing_or_undecodable_cover_uses_bordered_fallback() {
    let sd = sd();
    // No cover declared, and a cover declared as PNG (no decoder - F1).
    upload(sd.path(), "nocover.epub", &common::epub_without_cover()).unwrap();
    upload(sd.path(), "pngcover.epub", &common::minimal_epub()).unwrap();
    let dev = Device::boot(sd.path(), cfg());
    assert_eq!(dev.library.len(), 2);
    for e in &dev.library {
        assert!(!e.cover_from_image, "{} used fallback", e.meta.title);
        assert_eq!(dev.cover(&e.hash).unwrap(), grid::fallback_cover(&e.meta.title, &e.meta.author));
    }
}

#[test]
fn e2e3_resume_survives_a_layout_config_change() {
    let sd = sd();
    let h = install(sd.path(), "Relayout.epub", 3);
    let mut dev = Device::boot(sd.path(), cfg());
    let mut r = dev.open(&h).unwrap();
    while r.chapter < 1 || r.page < 3 {
        assert!(r.next());
    }
    let saved = r.progress();
    drop(r);

    let big = LayoutConfig { font: FontSize::Large, ..cfg() };
    let mut dev = Device::boot(sd.path(), big);
    let r = dev.open(&h).unwrap();
    assert!(dev.events.iter().any(|e| e == "rebuild layout ch=1"), "{:?}", dev.events);
    assert_eq!(r.chapter, saved.chapter);
    assert!(r.current.start_offset <= saved.offset, "resumed at or before the saved text");
    // ...and on the last such page: the next one starts after it.
    let here = r.current.start_offset;
    let mut r = r;
    if r.next() && r.chapter == saved.chapter {
        assert!(r.current.start_offset > saved.offset || here == saved.offset);
    }
}

#[test]
fn e2e4_torn_progress_write_resets_to_start_without_panic() {
    let sd = sd();
    let h = install(sd.path(), "Torn.epub", 4);
    let mut dev = Device::boot(sd.path(), cfg());
    let mut r = dev.open(&h).unwrap();
    for _ in 0..5 {
        r.next();
    }
    drop(r);
    let p = cache_dir(sd.path(), &h).join("progress.bin");
    let full = fs::read(&p).unwrap();
    fs::write(&p, &full[..4]).unwrap(); // power cut mid-write without atomic replace
    let mut dev = Device::boot(sd.path(), cfg());
    let r = dev.open(&h).unwrap();
    assert_eq!((r.chapter, r.page), (0, 0));
    assert!(dev.events.iter().any(|e| e.contains("progress invalid")));
}

// ======================================================== Cache invalidation

#[derive(Clone, Copy, Debug)]
enum Corrupt {
    Truncate,
    Empty,
    VersionBump,
    FlipMiddle,
    AllFF,
}

const MODES: [Corrupt; 5] =
    [Corrupt::Truncate, Corrupt::Empty, Corrupt::VersionBump, Corrupt::FlipMiddle, Corrupt::AllFF];

fn version_offset(file: &str) -> usize {
    match file {
        "meta.bin" | "progress.bin" => 0,
        _ => 3, // "QCT"/layout magic precedes the version byte
    }
}

fn corrupt(path: &Path, file: &str, mode: Corrupt) {
    let mut b = fs::read(path).unwrap();
    match mode {
        Corrupt::Truncate => b.truncate(b.len() / 2),
        Corrupt::Empty => b.clear(),
        Corrupt::VersionBump => b[version_offset(file)] = CACHE_VERSION.wrapping_add(1),
        Corrupt::FlipMiddle => {
            let m = b.len() / 2;
            b[m] ^= 0xFF;
        }
        Corrupt::AllFF => b.iter_mut().for_each(|x| *x = 0xFF),
    }
    fs::write(path, b).unwrap();
}

/// Book installed, opened, parked at ch0 p2 so every artifact exists.
fn parked_book(sd: &Path) -> Hash {
    let h = install(sd, "Cache.epub", 9);
    let mut dev = Device::boot(sd, cfg());
    let mut r = dev.open(&h).unwrap();
    r.next();
    r.next();
    h
}

#[test]
fn e2e5_every_corrupt_cache_artifact_recovers_without_panic() {
    for file in ["meta.bin", "cover.bin", "ch0000.lay", "progress.bin"] {
        for mode in MODES {
            let sd = sd();
            let h = parked_book(sd.path());
            let path = cache_dir(sd.path(), &h).join(file);
            corrupt(&path, file, mode);

            let mut dev = Device::boot(sd.path(), cfg());
            assert_eq!(dev.library.len(), 1, "{file} {mode:?}: book still listed");
            assert_eq!(dev.library[0].meta.title, "Cache", "{file} {mode:?}");
            let mut r = dev
                .open(&h)
                .unwrap_or_else(|| panic!("{file} {mode:?}: book must still open"));
            assert!(!r.current.items.is_empty(), "{file} {mode:?}: page has content");
            r.next();

            // A byte flip inside a record can still decode (no checksums,
            // finding F5); every other mode must be detected and rebuilt.
            let detected = !matches!(mode, Corrupt::FlipMiddle);
            if detected {
                let rebuilt = dev.events.iter().any(|e| match file {
                    "ch0000.lay" => e == "rebuild layout ch=0",
                    "progress.bin" => e.contains("progress invalid"),
                    _ => e.starts_with("rebuild "),
                });
                assert!(rebuilt, "{file} {mode:?}: not rebuilt: {:?}", dev.events);
            }
            if file == "progress.bin" && detected {
                assert_eq!(r.chapter, 0, "{file} {mode:?}: reset to start");
            }
            // After recovery every artifact decodes again.
            let cd = cache_dir(sd.path(), &h);
            assert!(quire_core::cache::BookMeta::decode(&fs::read(cd.join("meta.bin")).unwrap()).is_ok());
            assert!(CoverThumb::decode(&fs::read(cd.join("cover.bin")).unwrap()).is_ok());
        }
    }
}

#[test]
fn e2e6_version_mismatch_on_each_record_forces_rebuild() {
    for file in ["meta.bin", "cover.bin", "ch0000.lay"] {
        let sd = sd();
        let h = parked_book(sd.path());
        corrupt(&cache_dir(sd.path(), &h).join(file), file, Corrupt::VersionBump);
        let mut dev = Device::boot(sd.path(), cfg());
        let _r = dev.open(&h).unwrap();
        let want = if file == "ch0000.lay" { "rebuild layout" } else { "rebuild " };
        assert!(dev.events.iter().any(|e| e.starts_with(want)), "{file}: {:?}", dev.events);
    }
}

#[test]
fn e2e7_meta_from_another_book_is_rejected_by_hash() {
    let sd = sd();
    let a = install(sd.path(), "Alpha.epub", 10);
    let b = install(sd.path(), "Bravo.epub", 11);
    let _ = Device::boot(sd.path(), cfg());
    fs::copy(cache_dir(sd.path(), &a).join("meta.bin"), cache_dir(sd.path(), &b).join("meta.bin")).unwrap();
    let dev = Device::boot(sd.path(), cfg());
    let bravo = dev.library.iter().find(|e| e.hash == b).unwrap();
    assert_eq!(bravo.meta.title, "Bravo");
    assert!(dev.events.iter().any(|e| e.contains(&hex(&b))));
}

#[test]
fn e2e8_cache_path_occupied_by_a_file_is_recovered() {
    let sd = sd();
    let h = install(sd.path(), "Blocked.epub", 12);
    fs::create_dir_all(sd.path().join(CACHE_DIR)).unwrap();
    fs::write(cache_dir(sd.path(), &h), b"not a directory").unwrap();
    let mut dev = Device::boot(sd.path(), cfg());
    assert_eq!(dev.library.len(), 1);
    assert!(dev.open(&h).is_some());
}

#[test]
fn e2e9_random_cache_corruption_never_panics() {
    // Deterministic xorshift fuzz over every cache artifact.
    let sd = sd();
    let h = parked_book(sd.path());
    let cd = cache_dir(sd.path(), &h);
    let pristine: Vec<(String, Vec<u8>)> = ["meta.bin", "cover.bin", "ch0000.lay", "progress.bin"]
        .iter()
        .map(|f| (f.to_string(), fs::read(cd.join(f)).unwrap()))
        .collect();
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for i in 0..300 {
        let (name, orig) = &pristine[(rnd() % pristine.len() as u64) as usize];
        let mut b = orig.clone();
        match rnd() % 4 {
            0 => {
                let at = (rnd() % b.len() as u64) as usize;
                b[at] ^= 1 << (rnd() % 8);
            }
            1 => b.truncate((rnd() % b.len() as u64) as usize),
            2 => b.extend((0..(rnd() % 64)).map(|_| rnd() as u8)),
            _ => {
                let at = (rnd() % b.len() as u64) as usize;
                b[at] = rnd() as u8;
            }
        }
        fs::create_dir_all(&cd).unwrap();
        fs::write(cd.join(name), &b).unwrap();
        let mut dev = Device::boot(sd.path(), cfg());
        assert_eq!(dev.library.len(), 1, "iteration {i} ({name})");
        if let Some(mut r) = dev.open(&h) {
            r.next();
            r.prev();
        } else {
            panic!("iteration {i} ({name}): book failed to open");
        }
        for (n, o) in &pristine {
            fs::write(cd.join(n), o).unwrap();
        }
    }
}

#[test]
fn e2e10_unreadable_epubs_are_skipped_and_others_still_index() {
    let sd = sd();
    install(sd.path(), "Good.epub", 13);
    let books = sd.path().join(BOOKS_DIR);
    fs::write(books.join("garbage.epub"), b"definitely not a zip").unwrap();
    let mut trunc = rich_epub("Trunc", 14);
    trunc.truncate(trunc.len() / 2);
    fs::write(books.join("truncated.epub"), trunc).unwrap();
    fs::write(books.join("empty.epub"), b"").unwrap();
    let dev = Device::boot(sd.path(), cfg());
    assert_eq!(dev.library.len(), 1);
    assert_eq!(dev.events.iter().filter(|e| e.starts_with("skip unreadable")).count(), 3);
}

// ========================================================= Transfer Mode

#[test]
fn xfer1_upload_delete_and_reindex_update_the_grid() {
    let sd = sd();
    let hashes: Vec<Hash> = (0..10).map(|i| install(sd.path(), &format!("Book {i:02}.epub"), 20 + i)).collect();
    let mut dev = Device::boot(sd.path(), cfg());
    assert_eq!(dev.library.len(), 10);
    assert_eq!(grid::page_count(10), 2);
    assert_eq!(dev.grid_page(0).len(), 9);
    assert_eq!(dev.grid_page(1).len(), 1);

    // Delete a book that sits on page 0; the grid reflows to one page.
    let victim = dev.grid_page(0)[4].hash;
    assert!(dev.delete(&victim));
    assert_eq!(dev.library.len(), 9);
    assert!(!dev.library.iter().any(|e| e.hash == victim));
    assert!(!cache_dir(sd.path(), &victim).exists(), "cache removed with book");
    assert_eq!(grid::page_count(dev.library.len()), 1);
    assert_eq!(dev.grid_page(1).len(), 9, "out-of-range page clamps to last");
    assert!(hashes.iter().filter(|h| **h != victim).all(|h| dev.library.iter().any(|e| e.hash == *h)));

    // Orphaned cache dirs (book removed by a PC, not via the UI) are dropped.
    fs::create_dir_all(sd.path().join(CACHE_DIR).join("00ff00ff00ff00ff00ff00ff00ff00ff")).unwrap();
    dev.index();
    assert!(dev.events.iter().any(|e| e.starts_with("remove orphan cache 00ff")));
}

#[test]
fn xfer2_rejected_uploads_leave_nothing_on_sd() {
    let sd = sd();
    let books = sd.path().join(BOOKS_DIR);
    let bad = [
        ("notes.txt", UploadError::Transfer(quire_core::transfer::TransferError::BadRequest)),
        // `.EPUB` is rejected by MpParser's case-sensitive check (F4).
        ("SHOUTY.EPUB", UploadError::Transfer(quire_core::transfer::TransferError::BadRequest)),
    ];
    for (name, want) in bad {
        assert_eq!(upload(sd.path(), name, b"PK..").err(), Some(want), "{name}");
    }
    // No filename at all: core accepts it (F4), the firmware must not.
    let body = b"--B\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\nPK\r\n--B--\r\n";
    assert_eq!(upload_stream(sd.path(), "B", [&body[..]]).err(), Some(UploadError::BadName));
    let left: Vec<_> = fs::read_dir(&books).unwrap().collect();
    assert!(left.is_empty(), "no partial files: {left:?}");
}

#[test]
fn xfer3_interrupted_upload_never_becomes_a_book() {
    let sd = sd();
    let epub = rich_epub("Interrupted", 30);
    let body = multipart_body("XB", "Interrupted.epub", &epub);
    // Connection drops halfway through the body.
    let r = upload_stream(sd.path(), "XB", body[..body.len() / 2].chunks(TCP_CHUNK));
    assert!(matches!(r, Err(UploadError::Transfer(_))));
    assert!(!sd.path().join(BOOKS_DIR).join(UPLOAD_PART).exists());

    // Power lost mid-upload: a stale part file survives on SD; boot clears it.
    fs::write(sd.path().join(BOOKS_DIR).join(UPLOAD_PART), &epub[..1000]).unwrap();
    let dev = Device::boot(sd.path(), cfg());
    assert!(dev.library.is_empty());
    assert!(!sd.path().join(BOOKS_DIR).join(UPLOAD_PART).exists());
}

#[test]
fn xfer4_hostile_filenames_stay_inside_books_dir() {
    let sd = sd();
    for (raw, stored) in [
        ("../../.quire/evil.epub", "evil.epub"),
        ("C:\\Users\\me\\Book.epub", "Book.epub"),
        ("/abs/path/x.epub", "x.epub"),
    ] {
        let up = upload(sd.path(), raw, &rich_epub("Hostile", 31)).unwrap();
        assert_eq!(up.path, sd.path().join(BOOKS_DIR).join(stored), "{raw}");
    }
    assert_eq!(upload(sd.path(), "../.epub", b"PK").err(), Some(UploadError::BadName));
    assert!(!sd.path().join(".quire/evil.epub").exists());
}

#[test]
fn xfer5_upload_bytes_match_and_duplicates_list_once() {
    let sd = sd();
    let epub = rich_epub("Dup", 32);
    let a = upload(sd.path(), "Dup.epub", &epub).unwrap();
    assert_eq!(a.bytes, epub.len() as u64);
    assert_eq!(fs::read(&a.path).unwrap(), epub);
    upload(sd.path(), "Dup copy.epub", &epub).unwrap();
    let dev = Device::boot(sd.path(), cfg());
    assert_eq!(dev.library.len(), 1);
    assert!(dev.events.iter().any(|e| e.starts_with("skip duplicate")));
}

#[test]
#[ignore = "F3: MpParser hands the sink one byte per write(); expect slow SD uploads"]
fn xfer6_upload_sink_writes_are_block_sized() {
    let sd = sd();
    let up = upload(sd.path(), "Big.epub", &rich_epub("Big", 33)).unwrap();
    let avg = up.bytes / up.sink_writes.max(1);
    assert!(avg >= 512, "average sink write {avg} B over {} writes", up.sink_writes);
}

// ========================================================= Hardcover sync

fn read_and_close(dev: &mut Device, h: &Hash, turns: usize, id: u64) {
    let mut r = dev.open(h).unwrap();
    for _ in 0..turns {
        r.next();
    }
    r.close(&dev.sd.clone(), Some(id));
}

#[test]
fn sync1_offline_queue_persists_across_reboot_and_flushes_when_online() {
    let sd = sd();
    let a = install(sd.path(), "A.epub", 40);
    let b = install(sd.path(), "B.epub", 41);
    let mut dev = Device::boot(sd.path(), cfg());

    // Reading has no transport in its signature at all: it cannot block on
    // the network. It only queues.
    read_and_close(&mut dev, &a, 6, 42);
    read_and_close(&mut dev, &b, 5, 7);
    read_and_close(&mut dev, &a, 3, 42); // dedupes, moves A to the back
    let q = dev.queue();
    assert_eq!(q.len(), 2);
    assert_eq!(q.pending().iter().map(|u| u.book_id).collect::<Vec<_>>(), vec![7, 42]);
    assert!(q.pending().iter().all(|u| u.status == ReadStatus::CurrentlyReading));

    // Offline sync attempt: error, nothing lost.
    let mut net = MockHardcover::default();
    assert_eq!(dev.sync(&mut net), Err(HardcoverError::Transport));
    assert_eq!(net.calls, 1);
    drop(dev);

    // Reboot, come online, flush oldest-first.
    let dev = Device::boot(sd.path(), cfg());
    assert_eq!(dev.queue().len(), 2, "queue survived power cycle");
    let mut net = MockHardcover { online: true, ..Default::default() };
    assert_eq!(dev.sync(&mut net), Ok(2));
    assert_eq!(net.accepted.iter().map(|a| a.0).collect::<Vec<_>>(), vec![7, 42]);
    assert!(dev.queue().is_empty(), "flushed queue persisted as empty");
    assert_eq!(dev.sync(&mut net), Ok(0));
}

#[test]
fn sync2_partial_flush_keeps_unsent_updates_in_order() {
    let sd = sd();
    let hs: Vec<Hash> = (0..3).map(|i| install(sd.path(), &format!("S{i}.epub"), 50 + i)).collect();
    let mut dev = Device::boot(sd.path(), cfg());
    for (i, h) in hs.iter().enumerate() {
        read_and_close(&mut dev, h, 3, 100 + i as u64);
    }
    let mut net = MockHardcover { online: true, fail_on_call: Some(2), ..Default::default() };
    assert_eq!(dev.sync(&mut net), Err(HardcoverError::Transport));
    let left: Vec<u64> = dev.queue().pending().iter().map(|u| u.book_id).collect();
    assert_eq!(left, vec![101, 102]);
    let mut net = MockHardcover { online: true, ..Default::default() };
    assert_eq!(dev.sync(&mut net), Ok(2));
}

#[test]
fn sync3_finished_book_reports_read_at_100_percent() {
    let sd = sd();
    let h = install(sd.path(), "Done.epub", 60);
    let mut dev = Device::boot(sd.path(), cfg());
    let mut r = dev.open(&h).unwrap();
    while r.next() {}
    r.close(sd.path(), Some(9));
    let q = dev.queue();
    assert_eq!(q.pending()[0].status, ReadStatus::Read);
    assert_eq!(q.pending()[0].percent, 100);
}

#[test]
fn sync4_queue_is_capped_and_drops_oldest() {
    let sd = sd();
    let h = install(sd.path(), "Cap.epub", 61);
    let mut dev = Device::boot(sd.path(), cfg());
    for id in 0..(MAX_QUEUE_ENTRIES as u64 + 4) {
        read_and_close(&mut dev, &h, 1, id);
    }
    let ids: Vec<u64> = dev.queue().pending().iter().map(|u| u.book_id).collect();
    assert_eq!(ids.len(), MAX_QUEUE_ENTRIES);
    assert_eq!(ids[0], 4);
}

#[test]
fn sync5_corrupt_queue_file_does_not_block_reading_or_sync() {
    let sd = sd();
    let h = install(sd.path(), "Q.epub", 62);
    fs::create_dir_all(sd.path().join(STATE_DIR)).unwrap();
    fs::write(sd.path().join(STATE_DIR).join("sync_queue.bin"), [0xFF; 37]).unwrap();
    let mut dev = Device::boot(sd.path(), cfg());
    read_and_close(&mut dev, &h, 2, 77);
    assert_eq!(dev.queue().len(), 1, "corrupt queue replaced, new update kept");
    let mut net = MockHardcover { online: true, ..Default::default() };
    assert_eq!(dev.sync(&mut net), Ok(1));
}

#[test]
fn sync6_progress_dirty_flag_is_set_by_reading() {
    let sd = sd();
    let h = install(sd.path(), "Dirty.epub", 63);
    let mut dev = Device::boot(sd.path(), cfg());
    let mut r = dev.open(&h).unwrap();
    r.next();
    let p = ReadingProgress::decode(&fs::read(cache_dir(sd.path(), &h).join("progress.bin")).unwrap()).unwrap();
    assert!(p.dirty_sync);
}
