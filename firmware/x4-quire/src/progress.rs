//! Reading position on the card. **The only code in Quire that writes to it**,
//! and only inside `QUIRE/CACHE/<book>/`.
//!
//! Free of `esp-hal` imports so `quire-sim-tests/tests/progress_fat.rs` can
//! run this exact file against a real FAT32 image.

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
        let result = volumes
            .open_file_in_dir(dir, name, Mode::ReadWriteCreateOrAppend)
            .and_then(|file| {
                let written = volumes
                    .file_seek_from_start(file, 0)
                    .and_then(|()| volumes.write(file, &bytes));
                written.and(volumes.close_file(file))
            });
        let _ = volumes.close_dir(dir);
        result?;

        self.next_slot = 1 - self.next_slot;
        self.next_seq = self.next_seq.wrapping_add(1);
        Ok(())
    }
}

/// Open `QUIRE/CACHE/<book>`. `None` if absent and `create` is false.
///
/// A power cut while the driver is creating a folder can leave an entry that
/// points at the root or at an uninitialised cluster. Such a folder has no
/// `.` entry and is refused, so nothing is ever written through it; `fsck.fat`
/// repairs it.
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
    let mut dir = root;
    for name in [store::STATE_DIR, store::CACHE_DIR, book.as_str()] {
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
