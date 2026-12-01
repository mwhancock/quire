//! SD card access on the shared SPI bus: FAT, **read-only** for now.
//!
//! Every block write is refused, so nothing here can alter the card.

use core::cell::RefCell;
use core::ops::ControlFlow;

use embedded_hal_bus::spi::RefCellDevice;
use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, LfnBuffer, RawDirectory, SdCard, ShortFileName,
    TimeSource, Timestamp, VolumeIdx, VolumeManager,
};
use esp_hal::{delay::Delay, gpio::Output};
use esp_println::println;
use quire_core::library::{self, DirSource, Entry, ScanStats};

use crate::board::{spi_config, SharedSpiDevice, SpiBus, DISPLAY_SPI_HZ};

/// SD identification-mode clock limit.
const INIT_HZ: u32 = 400_000;
/// Holds a 255-unit FAT long name as UTF-8.
const LFN_BYTES: usize = 768;

type Card = SdCard<SharedSpiDevice, Delay>;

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
struct ReadOnly(Card);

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
) -> Result<Card, StorageError> {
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

struct Fat {
    volumes: VolumeManager<ReadOnly, NoClock>,
    root: RawDirectory,
}

impl DirSource for Fat {
    type Key = ShortFileName;
    type Error = StorageError;

    fn list(
        &mut self,
        path: &[ShortFileName],
        visit: &mut dyn FnMut(Entry<'_, ShortFileName>),
    ) -> Result<(), StorageError> {
        // Walk down from the root, holding one directory handle at a time.
        let mut dir = self.root;
        for name in path {
            let next = self.volumes.open_dir(dir, name);
            if dir != self.root {
                let _ = self.volumes.close_dir(dir);
            }
            dir = next.map_err(|_| StorageError::Fat)?;
        }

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
        if dir != self.root {
            let _ = self.volumes.close_dir(dir);
        }
        result.map_err(|_| StorageError::Fat)
    }
}

/// Initialise the card, log every EPUB found and return the totals.
///
/// Takes ownership of SD_CS for the rest of the program: the returned guard
/// must stay alive so the card remains deselected while the display is used.
pub fn scan_card(
    bus: &'static RefCell<SpiBus>,
    cs: Output<'static>,
    delay: Delay,
) -> (Option<impl Sized>, Result<ScanStats, StorageError>) {
    let card = match init_card(bus, cs, delay) {
        Ok(card) => card,
        Err(e) => return (None, Err(e)),
    };
    let volumes: VolumeManager<_, _> = VolumeManager::new(ReadOnly(card), NoClock);
    let root = volumes
        .open_raw_volume(VolumeIdx(0))
        .and_then(|v| volumes.open_root_dir(v));
    let Ok(root) = root else {
        return (Some(volumes), Err(StorageError::Fat));
    };
    let mut fat = Fat { volumes, root };
    let stats = library::scan(&mut fat, &mut |_, book| {
        println!("book: {} ({} bytes)", book.name, book.size);
    });
    (Some(fat.volumes), stats)
}
