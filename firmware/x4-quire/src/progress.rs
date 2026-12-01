//! Reading state on the card: each book's position, which book was read last,
//! and cached cover thumbnails. **The only code in Quire that writes to the card**, and only inside
//! `QUIRE/`.
//!
//! Free of `esp-hal` imports so `quire-sim-tests/tests/progress_fat.rs` can
//! run this exact file against a real FAT32 image.

use alloc::{string::String, vec::Vec};

use embedded_sdmmc::{BlockDevice, Error, Mode, RawDirectory, TimeSource, VolumeManager};
use quire_core::cache::ReadingProgress;
use quire_core::store::{self, BookId};

/// Payload: the full book id, then the position.
const RECORD: usize = 16 + ReadingProgress::ENCODED_LEN;
/// Payload plus the slot header and CRC.
const SLOT_BYTES: usize = RECORD + 12;

/// Where the next save of one book's position goes.
pub struct ProgressStore {
    id: BookId,
    next_slot: usize,
    next_seq: u32,
}

impl ProgressStore {
    /// Read the saved position, if any. Never writes.
    pub fn load<D, T>(
        volumes: &VolumeManager<D, T>,
        root: RawDirectory,
        id: BookId,
    ) -> Result<(Self, Option<ReadingProgress>), Error<D::Error>>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        let mut buf = [[0u8; SLOT_BYTES]; 2];
        let mut len = [0; 2];
        if let Some(dir) = book_dir(volumes, root, &id, false)? {
            let result: Result<(), Error<D::Error>> = (|| {
                for i in 0..2 {
                    len[i] = read_file(volumes, dir, store::PROGRESS_FILES[i], &mut buf[i])?;
                }
                Ok(())
            })();
            let _ = volumes.close_dir(dir);
            result?;
        }

        let slots = store::read_slots(&buf[0][..len[0]], &buf[1][..len[1]]);
        let saved = slots
            .current
            .filter(|p| p.len() == RECORD && p[..16] == id)
            .and_then(|p| ReadingProgress::decode(&p[16..]).ok());
        let this = Self {
            id,
            next_slot: slots.next_slot,
            next_seq: slots.next_seq,
        };
        Ok((this, saved))
    }

    /// Overwrite the older of the two slots, creating folders as needed.
    pub fn save<D, T>(
        &mut self,
        volumes: &VolumeManager<D, T>,
        root: RawDirectory,
        progress: &ReadingProgress,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        let mut record = [0u8; RECORD];
        record[..16].copy_from_slice(&self.id);
        record[16..].copy_from_slice(&progress.encode());
        let bytes = store::encode_slot(self.next_seq, &record);

        let Some(dir) = book_dir(volumes, root, &self.id, true)? else {
            return Err(Error::NotFound);
        };
        // Records have a fixed size and are overwritten in place, so only the
        // first save of a slot allocates space on the card.
        let name = store::PROGRESS_FILES[self.next_slot];
        let result = write_file(volumes, dir, name, &bytes);
        let _ = volumes.close_dir(dir);
        result?;

        self.next_slot = 1 - self.next_slot;
        self.next_seq = self.next_seq.wrapping_add(1);
        Ok(())
    }
}

/// Open `QUIRE/CACHE/<book>`. `None` if absent and `create` is false.
fn book_dir<D, T>(
    volumes: &VolumeManager<D, T>,
    root: RawDirectory,
    id: &BookId,
    create: bool,
) -> Result<Option<RawDirectory>, Error<D::Error>>
where
    D: BlockDevice,
    T: TimeSource,
{
    let book = store::cache_dir_name(id);
    let names = [store::STATE_DIR, store::CACHE_DIR, book.as_str()];
    open_dirs(volumes, root, &names, create)
}

/// Walk down `names` from the root, creating folders if `create`.
///
/// A power cut while the driver is creating a folder can leave an entry that
/// points at the root or at an uninitialised cluster. Such a folder has no
/// `.` entry and is refused, so nothing is ever written through it; `fsck.fat`
/// repairs it.
fn open_dirs<D, T>(
    volumes: &VolumeManager<D, T>,
    root: RawDirectory,
    names: &[&str],
    create: bool,
) -> Result<Option<RawDirectory>, Error<D::Error>>
where
    D: BlockDevice,
    T: TimeSource,
{
    let mut dir = root;
    for &name in names {
        let next = match volumes.open_dir(dir, name) {
            Err(Error::NotFound) if create => volumes
                .make_dir_in_dir(dir, name)
                .and_then(|()| volumes.open_dir(dir, name)),
            other => other,
        };
        if dir != root {
            let _ = volumes.close_dir(dir);
        }
        dir = match next {
            Ok(next) => {
                if volumes.find_directory_entry(next, ".").is_err() {
                    let _ = volumes.close_dir(next);
                    return Err(Error::Unsupported);
                }
                next
            }
            Err(Error::NotFound) if !create => return Ok(None),
            Err(e) => return Err(e),
        };
    }
    Ok(Some(dir))
}

/// Longest book path remembered: four folders and a file, as 8.3 names.
const MAX_PATH: usize = 96;
/// Flag byte and path, plus the slot header and CRC.
const LAST_SLOT_BYTES: usize = 1 + MAX_PATH + 12;

/// The book read last, as a `/`-separated path of 8.3 names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastRead {
    pub path: String,
    /// Set while it is being reopened at start-up. Still set at the next
    /// start means that attempt failed, so it must not be repeated.
    pub reopening: bool,
}

/// Where the next record of the last-read book goes.
pub struct LastStore {
    next_slot: usize,
    next_seq: u32,
}

impl LastStore {
    /// Read the record, if any. Never writes.
    pub fn load<D, T>(
        volumes: &VolumeManager<D, T>,
        root: RawDirectory,
    ) -> Result<(Self, Option<LastRead>), Error<D::Error>>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        let mut buf = [[0u8; LAST_SLOT_BYTES]; 2];
        let mut len = [0; 2];
        if let Some(dir) = open_dirs(volumes, root, &[store::STATE_DIR], false)? {
            let result: Result<(), Error<D::Error>> = (|| {
                for i in 0..2 {
                    len[i] = read_file(volumes, dir, store::LAST_FILES[i], &mut buf[i])?;
                }
                Ok(())
            })();
            let _ = volumes.close_dir(dir);
            result?;
        }

        let slots = store::read_slots(&buf[0][..len[0]], &buf[1][..len[1]]);
        let last = slots.current.and_then(|record| {
            let (&flag, path) = record.split_first()?;
            Some(LastRead {
                path: String::from(core::str::from_utf8(path).ok()?),
                reopening: flag != 0,
            })
        });
        let this = Self {
            next_slot: slots.next_slot,
            next_seq: slots.next_seq,
        };
        Ok((this, last))
    }

    /// Overwrite the older slot. A path too long to hold is refused.
    pub fn save<D, T>(
        &mut self,
        volumes: &VolumeManager<D, T>,
        root: RawDirectory,
        last: &LastRead,
    ) -> Result<(), Error<D::Error>>
    where
        D: BlockDevice,
        T: TimeSource,
    {
        if last.path.len() > MAX_PATH {
            return Err(Error::Unsupported);
        }
        let mut record = Vec::with_capacity(1 + last.path.len());
        record.push(u8::from(last.reopening));
        record.extend_from_slice(last.path.as_bytes());
        let bytes = store::encode_slot(self.next_seq, &record);

        let Some(dir) = open_dirs(volumes, root, &[store::STATE_DIR], true)? else {
            return Err(Error::NotFound);
        };
        let result = write_file(volumes, dir, store::LAST_FILES[self.next_slot], &bytes);
        let _ = volumes.close_dir(dir);
        result?;

        self.next_slot = 1 - self.next_slot;
        self.next_seq = self.next_seq.wrapping_add(1);
        Ok(())
    }
}

/// A cached record in `QUIRE/THUMB/`. `None` if missing or damaged.
pub fn load_thumb<D, T>(
    volumes: &VolumeManager<D, T>,
    root: RawDirectory,
    name: &str,
    max: usize,
) -> Result<Option<Vec<u8>>, Error<D::Error>>
where
    D: BlockDevice,
    T: TimeSource,
{
    let names = [store::STATE_DIR, store::THUMB_DIR];
    let Some(dir) = open_dirs(volumes, root, &names, false)? else {
        return Ok(None);
    };
    let mut buf = alloc::vec![0u8; max + 12];
    let len = read_file(volumes, dir, name, &mut buf);
    let _ = volumes.close_dir(dir);
    Ok(store::decode_slot(&buf[..len?]).map(|(_, record)| record.to_vec()))
}

/// Thumbnails can be remade, so one checksummed copy is enough.
pub fn save_thumb<D, T>(
    volumes: &VolumeManager<D, T>,
    root: RawDirectory,
    name: &str,
    record: &[u8],
) -> Result<(), Error<D::Error>>
where
    D: BlockDevice,
    T: TimeSource,
{
    let names = [store::STATE_DIR, store::THUMB_DIR];
    let Some(dir) = open_dirs(volumes, root, &names, true)? else {
        return Err(Error::NotFound);
    };
    let result = write_file(volumes, dir, name, &store::encode_slot(0, record));
    let _ = volumes.close_dir(dir);
    result
}

/// Overwrite the start of a file in place, creating it if needed.
fn write_file<D, T>(
    volumes: &VolumeManager<D, T>,
    dir: RawDirectory,
    name: &str,
    bytes: &[u8],
) -> Result<(), Error<D::Error>>
where
    D: BlockDevice,
    T: TimeSource,
{
    let file = volumes.open_file_in_dir(dir, name, Mode::ReadWriteCreateOrAppend)?;
    let written = volumes
        .file_seek_from_start(file, 0)
        .and_then(|()| volumes.write(file, bytes));
    written.and(volumes.close_file(file))
}

/// Read up to `buf.len()` bytes; a missing file reads as empty.
fn read_file<D, T>(
    volumes: &VolumeManager<D, T>,
    dir: RawDirectory,
    name: &str,
    buf: &mut [u8],
) -> Result<usize, Error<D::Error>>
where
    D: BlockDevice,
    T: TimeSource,
{
    let file = match volumes.open_file_in_dir(dir, name, Mode::ReadOnly) {
        Ok(file) => file,
        Err(Error::NotFound) => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut len = 0;
    let result = loop {
        match volumes.read(file, &mut buf[len..]) {
            Ok(0) => break Ok(len),
            Ok(n) => len += n,
            Err(e) => break Err(e),
        }
    };
    let _ = volumes.close_file(file);
    result
}
