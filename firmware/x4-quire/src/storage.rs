//! SD card access on the shared SPI bus: FAT, **read-only** for now.
//!
//! Every block write is refused, so nothing here can alter the card.

use core::cell::RefCell;
use core::ops::ControlFlow;

use embedded_hal_bus::spi::RefCellDevice;
use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, LfnBuffer, Mode, RawDirectory, RawFile, SdCard,
    ShortFileName, TimeSource, Timestamp, VolumeIdx, VolumeManager,
};
use esp_hal::{delay::Delay, gpio::Output};
use quire_core::epub::{EpubError, Source};
use quire_core::library::{self, DirSource, Entry, ScanStats};

use crate::board::{spi_config, SharedSpiDevice, SpiBus, DISPLAY_SPI_HZ};

/// SD identification-mode clock limit.
const INIT_HZ: u32 = 400_000;
/// Holds a 255-unit FAT long name as UTF-8.
const LFN_BYTES: usize = 768;

type Sd = SdCard<SharedSpiDevice, Delay>;

#[derive(Debug)]
pub enum StorageError {
    Clock,
    Spi,
    /// No card, or it did not complete initialisation.
    Card,
    /// No readable FAT volume, or a directory could not be read.
    Fat,
}

/// Refuses all writes.
struct ReadOnly(Sd);

#[derive(Debug)]
struct DeviceError;

impl core::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SD block access failed or refused")
    }
}

impl core::error::Error for DeviceError {}

impl BlockDevice for ReadOnly {
    type Error = DeviceError;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), DeviceError> {
        self.0.read(blocks, start).map_err(|_| DeviceError)
    }

    fn write(&self, _: &[Block], _: BlockIdx) -> Result<(), DeviceError> {
        Err(DeviceError)
    }

    fn num_blocks(&self) -> Result<BlockCount, DeviceError> {
        self.0.num_blocks().map_err(|_| DeviceError)
    }
}

/// The board has no clock; timestamps only matter for writes.
struct NoClock;

impl TimeSource for NoClock {
    fn get_timestamp(&self) -> Timestamp {
        Timestamp {
            year_since_1970: 0,
            zero_indexed_month: 0,
            zero_indexed_day: 0,
            hours: 0,
            minutes: 0,
            seconds: 0,
        }
    }
}

/// Bring up the card. The bus is back at display speed on every path.
fn init_card(
    bus: &'static RefCell<SpiBus>,
    cs: Output<'static>,
    delay: Delay,
) -> Result<Sd, StorageError> {
    let set = |hz| {
        bus.borrow_mut()
            .apply_config(&spi_config(hz))
            .map_err(|_| StorageError::Clock)
    };
    set(INIT_HZ)?;
    // >= 74 clocks with CS high before the first command.
    let clocks = bus.borrow_mut().write(&[0xFF; 10]);
    // `Output`'s pin error type is `Infallible`, so this cannot fail.
    let card = SdCard::new(RefCellDevice::new(bus, cs, delay).unwrap(), delay);
    let ready = card.num_bytes();
    set(DISPLAY_SPI_HZ)?;
    clocks.map_err(|_| StorageError::Spi)?;
    ready.map_err(|_| StorageError::Card)?;
    Ok(card)
}

/// A mounted card. Holds SD_CS, so it must live as long as the display is
/// in use.
pub struct Card {
    volumes: VolumeManager<ReadOnly, NoClock>,
    root: RawDirectory,
}

impl Card {
    /// Walk down from the root, holding one directory handle at a time.
    fn open_dir(&self, path: &[ShortFileName]) -> Result<RawDirectory, StorageError> {
        let mut dir = self.root;
        for name in path {
            let next = self.volumes.open_dir(dir, name);
            self.close_dir(dir);
            dir = next.map_err(|_| StorageError::Fat)?;
        }
        Ok(dir)
    }

    fn close_dir(&self, dir: RawDirectory) {
        if dir != self.root {
            let _ = self.volumes.close_dir(dir);
        }
    }

    /// Open a file found by the scan.
    pub fn open(
        &self,
        dir: &[ShortFileName],
        name: &ShortFileName,
    ) -> Result<BookFile<'_>, StorageError> {
        let dir = self.open_dir(dir)?;
        let file = self.volumes.open_file_in_dir(dir, name, Mode::ReadOnly);
        self.close_dir(dir);
        let file = file.map_err(|_| StorageError::Fat)?;
        let mut book = BookFile {
            card: self,
            file,
            len: 0,
        };
        book.len = self
            .volumes
            .file_length(file)
            .map_err(|_| StorageError::Fat)?;
        Ok(book)
    }
}

/// An open file, closed on drop.
pub struct BookFile<'a> {
    card: &'a Card,
    file: RawFile,
    len: u32,
}

impl Source for BookFile<'_> {
    fn len(&self) -> u64 {
        self.len.into()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, EpubError> {
        if offset >= u64::from(self.len) {
            return Ok(0);
        }
        let volumes = &self.card.volumes;
        // Seeking backwards walks the cluster chain, so only seek if needed.
        if volumes.file_offset(self.file).map_err(|_| EpubError::Io)? != offset as u32 {
            volumes
                .file_seek_from_start(self.file, offset as u32)
                .map_err(|_| EpubError::Io)?;
        }
        volumes.read(self.file, buf).map_err(|_| EpubError::Io)
    }
}

impl Drop for BookFile<'_> {
    fn drop(&mut self) {
        let _ = self.card.volumes.close_file(self.file);
    }
}

impl DirSource for Card {
    type Key = ShortFileName;
    type Error = StorageError;

    fn list(
        &mut self,
        path: &[ShortFileName],
        visit: &mut dyn FnMut(Entry<'_, ShortFileName>),
    ) -> Result<(), StorageError> {
        let dir = self.open_dir(path)?;
        let mut storage = [0u8; LFN_BYTES];
        let mut lfn = LfnBuffer::new(&mut storage);
        let result = self.volumes.iterate_dir_lfn(dir, &mut lfn, |de, long| {
            if !de.attributes.is_volume() && !de.attributes.is_hidden() {
                let mut short = crate::LineBuf::new();
                let name = long.unwrap_or_else(|| {
                    let _ = core::fmt::Write::write_fmt(&mut short, format_args!("{}", de.name));
                    short.as_str()
                });
                visit(Entry {
                    name,
                    key: de.name.clone(),
                    is_dir: de.attributes.is_directory(),
                    size: de.size,
                });
            }
            ControlFlow::Continue(())
        });
        self.close_dir(dir);
        result.map_err(|_| StorageError::Fat)
    }
}

/// Initialise the card and pass every EPUB to `on_book`.
///
/// Takes ownership of SD_CS for the rest of the program: keep the returned
/// card alive so it remains deselected while the display is used.
pub fn scan_card(
    bus: &'static RefCell<SpiBus>,
    cs: Output<'static>,
    delay: Delay,
    on_book: &mut dyn FnMut(&[ShortFileName], &Entry<'_, ShortFileName>),
) -> (Option<Card>, Result<ScanStats, StorageError>) {
    let sd = match init_card(bus, cs, delay) {
        Ok(sd) => sd,
        Err(e) => return (None, Err(e)),
    };
    let volumes: VolumeManager<_, _> = VolumeManager::new(ReadOnly(sd), NoClock);
    let root = volumes
        .open_raw_volume(VolumeIdx(0))
        .and_then(|v| volumes.open_root_dir(v));
    let Ok(root) = root else {
        // Dropping `volumes` releases SD_CS; nothing else will select the card.
        return (None, Err(StorageError::Fat));
    };
    let mut card = Card { volumes, root };
    let stats = library::scan(&mut card, on_book);
    (Some(card), stats)
}
