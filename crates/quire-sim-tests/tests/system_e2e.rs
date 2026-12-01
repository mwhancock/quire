//! Wi-Fi transfer and Hardcover sync on a simulated SD card (VERIFICATION.md
//! XFER-H*, SYNC-H*), ahead of the firmware code for them.
//!
//! The device model in `support/mod.rs` still uses the early `books/` and
//! `.quire/` layout; rework it when those features are built (DECISIONS 5-7).
//! Reading, caching and storage are tested against the real modules in
//! `reader.rs`, `library_scan.rs`, `progress_fat.rs` and `thumbs.rs`.
//!
//! "Power cycle" = drop every in-RAM object and `Device::boot` again from the
//! same SD directory; only what reached the SD survives.

mod support;

use std::fs;
use std::path::Path;

use quire_core::cache::ReadingProgress;
use quire_core::grid;
use quire_core::hardcover::{HardcoverError, ReadStatus, MAX_QUEUE_ENTRIES};
use quire_core::layout::LayoutConfig;
use support::*;

fn sd() -> tempfile::TempDir {
    tempfile::TempDir::new().unwrap()
}

fn cfg() -> LayoutConfig {
    LayoutConfig::default()
}

/// Upload + index one rich book, returning its hash.
fn install(sd: &Path, name: &str, seed: u8) -> Hash {
    let up = upload(sd, name, &rich_epub(name.trim_end_matches(".epub"), seed)).expect("upload");
    hash_file(&up.path).unwrap()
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
