//! The firmware's own `progress.rs` against a real FAT32 filesystem.
//!
//! Needs `mkfs.fat` and `fsck.fat` (dosfstools) on PATH.

extern crate alloc;

#[path = "../../../firmware/x4-quire/src/progress.rs"]
mod progress;

use std::cell::{Cell, RefCell};
use std::process::Command;
use std::rc::Rc;

use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, Mode, RawDirectory, TimeSource, Timestamp, VolumeIdx,
    VolumeManager,
};
use progress::{LastRead, LastStore, ProgressStore};
use quire_core::cache::ReadingProgress;

const PART_START: usize = 2048;
const BLOCKS: usize = 64 * 1024 * 1024 / 512;
const KEEP: &[u8] = b"a book that must not change";

type Image = Rc<RefCell<Vec<u8>>>;

struct Card {
    image: Image,
    /// Block writes allowed before "power is lost".
    writes_left: Rc<Cell<usize>>,
}

#[derive(Debug)]
struct PowerCut;
impl std::fmt::Display for PowerCut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("power cut")
    }
}
impl std::error::Error for PowerCut {}

impl BlockDevice for Card {
    type Error = PowerCut;
    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), PowerCut> {
        let image = self.image.borrow();
        for (i, b) in blocks.iter_mut().enumerate() {
            let at = (start.0 as usize + i) * 512;
            b.contents.copy_from_slice(&image[at..at + 512]);
        }
        Ok(())
    }
    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), PowerCut> {
        let mut image = self.image.borrow_mut();
        for (i, b) in blocks.iter().enumerate() {
            let left = self.writes_left.get().checked_sub(1).ok_or(PowerCut)?;
            self.writes_left.set(left);
            let at = (start.0 as usize + i) * 512;
            image[at..at + 512].copy_from_slice(&b.contents);
        }
        Ok(())
    }
    fn num_blocks(&self) -> Result<BlockCount, PowerCut> {
        Ok(BlockCount((self.image.borrow().len() / 512) as u32))
    }
}

struct Clock;
impl TimeSource for Clock {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp {
            year_since_1970: 56,
            zero_indexed_month: 0,
            zero_indexed_day: 0,
            hours: 0,
            minutes: 0,
            seconds: 0,
        }
    }
}

fn run(program: &str, args: &[&str]) -> (bool, String) {
    let out = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{program} (dosfstools) is needed: {e}"));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.success(), text)
}

/// An MBR card with one FAT32 partition holding `KEEP.TXT`.
fn new_card() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("part.img");
    let sectors = BLOCKS - PART_START;
    std::fs::File::create(&path)
        .unwrap()
        .set_len(sectors as u64 * 512)
        .unwrap();
    let (ok, _) = run("mkfs.fat", &["-F", "32", "-s", "1", path.to_str().unwrap()]);
    assert!(ok);

    let mut image = vec![0u8; PART_START * 512];
    image.extend(std::fs::read(&path).unwrap());
    let entry = &mut image[446..462];
    entry[4] = 0x0C;
    entry[8..12].copy_from_slice(&(PART_START as u32).to_le_bytes());
    entry[12..16].copy_from_slice(&(sectors as u32).to_le_bytes());
    image[510..512].copy_from_slice(&[0x55, 0xAA]);

    let image = Rc::new(RefCell::new(image));
    mounted(&image, usize::MAX, |volumes, root| {
        let f = volumes
            .open_file_in_dir(root, "KEEP.TXT", Mode::ReadWriteCreate)
            .unwrap();
        volumes.write(f, KEEP).unwrap();
        volumes.close_file(f).unwrap();
    });
    Rc::try_unwrap(image).unwrap().into_inner()
}

/// Mount as after a power-on, with `writes` block writes before failure.
fn mounted<R>(
    image: &Image,
    writes: usize,
    f: impl FnOnce(&VolumeManager<Card, Clock>, RawDirectory) -> R,
) -> R {
    let card = Card {
        image: image.clone(),
        writes_left: Rc::new(Cell::new(writes)),
    };
    let volumes: VolumeManager<_, _> = VolumeManager::new(card, Clock);
    let volume = volumes.open_raw_volume(VolumeIdx(0)).unwrap();
    let root = volumes.open_root_dir(volume).unwrap();
    f(&volumes, root)
}

fn at(page: u16) -> ReadingProgress {
    ReadingProgress {
        chapter: 3,
        page,
        offset: u32::from(page) * 700,
        dirty_sync: true,
    }
}

/// `Err` = a damaged folder was refused. Loading never writes.
fn try_load(image: &Image, id: [u8; 16]) -> Result<Option<ReadingProgress>, ()> {
    mounted(image, 0, |v, root| {
        ProgressStore::load(v, root, id)
            .map(|(_, saved)| saved)
            .map_err(|_| ())
    })
}

fn load(image: &Image, id: [u8; 16]) -> Option<ReadingProgress> {
    try_load(image, id).expect("readable")
}

fn root_names(image: &Image) -> Vec<String> {
    mounted(image, 0, |v, root| {
        let mut names = Vec::new();
        v.iterate_dir(root, |e| {
            if !e.attributes.is_volume() {
                names.push(e.name.to_string());
            }
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        names
    })
}

fn save(image: &Image, id: [u8; 16], page: u16, writes: usize) -> bool {
    mounted(image, writes, |v, root| {
        ProgressStore::load(v, root, id)
            .and_then(|(mut store, _)| store.save(v, root, &at(page)))
            .is_ok()
    })
}

fn keep_file_is_intact(image: &Image) {
    mounted(image, 0, |v, root| {
        let f = v
            .open_file_in_dir(root, "KEEP.TXT", Mode::ReadOnly)
            .unwrap();
        let mut buf = [0u8; 64];
        let n = v.read(f, &mut buf).unwrap();
        assert_eq!(&buf[..n], KEEP);
    });
}

fn fsck(image: &Image) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("part.img");
    std::fs::write(&path, &image.borrow()[PART_START * 512..]).unwrap();
    let (ok, report) = run("fsck.fat", &["-n", path.to_str().unwrap()]);
    assert!(ok, "{report}");
}

#[test]
fn positions_survive_remounts_and_leave_a_clean_filesystem() {
    let image: Image = Rc::new(RefCell::new(new_card()));
    let (a, b) = ([0x11; 16], [0x22; 16]);
    assert_eq!(load(&image, a), None);

    for page in 0..40 {
        assert!(save(&image, a, page, usize::MAX));
        assert_eq!(load(&image, a), Some(at(page)));
    }
    assert!(save(&image, b, 7, usize::MAX));
    assert_eq!(load(&image, a), Some(at(39)));
    assert_eq!(load(&image, b), Some(at(7)));

    // Several saves from one load, as during a reading session.
    mounted(&image, usize::MAX, |v, root| {
        let (mut store, saved) = ProgressStore::load(v, root, b).unwrap();
        assert_eq!(saved, Some(at(7)));
        for page in 8..13 {
            store.save(v, root, &at(page)).unwrap();
        }
    });
    assert_eq!(load(&image, b), Some(at(12)));

    // A clashing folder name belongs to whichever id the record carries.
    let mut clash = a;
    clash[15] = 0;
    assert_eq!(load(&image, clash), None);

    keep_file_is_intact(&image);
    fsck(&image);
}

#[test]
fn power_cut_during_any_save_keeps_the_old_or_new_position() {
    let id = [0x5A; 16];
    let fresh = new_card();
    // `before` saves done, then one more that is cut after `writes` blocks.
    for before in 0..4u16 {
        let base: Image = Rc::new(RefCell::new(fresh.clone()));
        for page in 0..before {
            assert!(save(&base, id, page, usize::MAX));
        }
        let old = before.checked_sub(1).map(at);
        for writes in 0.. {
            let image: Image = Rc::new(RefCell::new(base.borrow().clone()));
            let finished = save(&image, id, before, writes);
            keep_file_is_intact(&image);

            match try_load(&image, id) {
                Ok(got) => {
                    assert!(
                        got == old || got == Some(at(before)),
                        "{before}/{writes}: {got:?}"
                    );
                    // The next session can still save.
                    assert!(save(&image, id, 100, usize::MAX), "{before}/{writes}");
                    assert_eq!(load(&image, id), Some(at(100)));
                }
                // Only the very first save creates folders.
                Err(()) => {
                    assert_eq!(before, 0, "{writes}");
                    assert!(!save(&image, id, 100, usize::MAX), "{writes}");
                }
            }
            // Nothing is ever created outside QUIRE.
            for name in root_names(&image) {
                assert!(
                    name == "KEEP.TXT" || name == "QUIRE",
                    "{before}/{writes}: {name}"
                );
            }
            keep_file_is_intact(&image);

            if finished {
                break;
            }
        }
    }
}

#[test]
fn saving_works_when_the_root_folder_is_full_and_must_grow() {
    let fresh = new_card();
    // With 512-byte clusters a folder cluster holds 16 entries, so these
    // counts put `QUIRE` before, on and after cluster boundaries.
    for files in 10..50 {
        let image: Image = Rc::new(RefCell::new(fresh.clone()));
        mounted(&image, usize::MAX, |v, root| {
            for i in 0..files {
                let name = format!("F{i}.TXT");
                let f = v
                    .open_file_in_dir(root, name.as_str(), Mode::ReadWriteCreate)
                    .unwrap();
                v.write(f, name.as_bytes()).unwrap();
                v.close_file(f).unwrap();
            }
        });
        assert!(save(&image, [9; 16], 5, usize::MAX), "{files}");
        assert_eq!(load(&image, [9; 16]), Some(at(5)), "{files}");
        keep_file_is_intact(&image);
        fsck(&image);
    }
}

fn last(path: &str, reopening: bool) -> LastRead {
    LastRead {
        path: path.into(),
        reopening,
    }
}

fn load_last(image: &Image) -> Option<LastRead> {
    mounted(image, 0, |v, root| {
        LastStore::load(v, root).expect("readable").1
    })
}

fn save_last(image: &Image, record: &LastRead, writes: usize) -> bool {
    mounted(image, writes, |v, root| {
        LastStore::load(v, root)
            .and_then(|(mut store, _)| store.save(v, root, record))
            .is_ok()
    })
}

#[test]
fn the_last_read_book_is_remembered_beside_positions() {
    let image: Image = Rc::new(RefCell::new(new_card()));
    assert_eq!(load_last(&image), None);
    // Longer then shorter: a stale tail must not matter.
    for record in [
        last("GWYNNE~1/ATIMEO~1.EPU", false),
        last("DUST.EPU", true),
        last("DUST.EPU", false),
    ] {
        assert!(save_last(&image, &record, usize::MAX));
        assert_eq!(load_last(&image), Some(record));
    }
    assert!(save(&image, [1; 16], 3, usize::MAX));
    assert_eq!(load(&image, [1; 16]), Some(at(3)));
    assert_eq!(load_last(&image), Some(last("DUST.EPU", false)));
    assert!(!save_last(&image, &last(&"A".repeat(97), false), usize::MAX));
    keep_file_is_intact(&image);
    fsck(&image);

    // A cut during an overwrite keeps the old or the new record.
    let new = last("OTHER.EPU", false);
    for writes in 0.. {
        let copy: Image = Rc::new(RefCell::new(image.borrow().clone()));
        let finished = save_last(&copy, &new, writes);
        let got = load_last(&copy);
        assert!(
            got == Some(new.clone()) || got == Some(last("DUST.EPU", false)),
            "{writes}: {got:?}"
        );
        if finished {
            break;
        }
    }
}

#[test]
fn many_thumbnails_are_stored_and_read_back() {
    let image: Image = Rc::new(RefCell::new(new_card()));
    // As many files as a few grid pages, enough to grow the folder.
    let record = |i: u32| -> Vec<u8> { (0..3500).map(|b| (b * 7 + i) as u8).collect() };
    mounted(&image, usize::MAX, |v, root| {
        assert_eq!(progress::load_thumb(v, root, "A.BIN", 4000).unwrap(), None);
        for i in 0..60 {
            let name = format!("{i:08X}.BIN");
            progress::save_thumb(v, root, &name, &record(i)).unwrap();
        }
        // Replacing one leaves the others alone.
        progress::save_thumb(v, root, "00000005.BIN", &record(99)).unwrap();
    });
    mounted(&image, 0, |v, root| {
        for i in 0..60 {
            let name = format!("{i:08X}.BIN");
            let expected = record(if i == 5 { 99 } else { i });
            assert_eq!(
                progress::load_thumb(v, root, &name, 4000).unwrap(),
                Some(expected)
            );
        }
    });
    keep_file_is_intact(&image);
    fsck(&image);
}
