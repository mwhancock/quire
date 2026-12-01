//! Minimal SPI-mode SD card probe for shared-bus verification (`diag` only).
//!
//! This is deliberately not a storage driver: it speaks just enough of the
//! SD SPI protocol (CMD0/8/55/41/58/16/13/17/24) to prove that the card and
//! the SSD1677 can share SCLK/MOSI/MISO without contention. FAT access belongs
//! in `storage.rs`.
//!
//! CS is driven by hand rather than through `RefCellDevice` because SD needs
//! clocks with CS high (power-up, and one trailing byte after each command
//! so the card releases MISO), and because response/token polling must run
//! inside a single CS-low window.

use core::cell::RefCell;

use embedded_hal::spi::SpiBus as _;
use esp_hal::{
    gpio::Output,
    time::{Duration, Instant},
};

use crate::board::{spi_config, SpiBus, DISPLAY_SPI_HZ};

pub const BLOCK: usize = 512;
/// SD identification-mode clock limit.
const INIT_HZ: u32 = 400_000;
const INIT_TIMEOUT: Duration = Duration::from_millis(1000);
const READ_TOKEN_TIMEOUT: Duration = Duration::from_millis(200);
const WRITE_BUSY_TIMEOUT: Duration = Duration::from_millis(500);
const DATA_TOKEN: u8 = 0xFE;

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // fields are surfaced through `Debug` in DIAG lines
pub enum SdError {
    /// CMD0 never returned "idle" (0x01): no card, MISO stuck, or CS wiring.
    NoCard(u8),
    /// A command returned an unexpected R1.
    Cmd {
        cmd: u8,
        r1: u8,
    },
    /// CMD8 echo pattern mismatch (signal integrity problem).
    BadEcho([u8; 4]),
    InitTimeout,
    /// No data token: `0xFF` = timeout, anything else = card error token.
    Token(u8),
    WriteRejected(u8),
    BusyTimeout,
    Spi,
    Clock,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CardInfo {
    /// Responded to CMD8 (SD spec v2+).
    pub v2: bool,
    /// SDHC/SDXC: block addressing.
    pub high_capacity: bool,
}

pub struct SdProbe<'a> {
    bus: &'static RefCell<SpiBus>,
    cs: &'a mut Output<'static>,
    info: CardInfo,
}

impl<'a> SdProbe<'a> {
    pub fn new(bus: &'static RefCell<SpiBus>, cs: &'a mut Output<'static>) -> Self {
        Self {
            bus,
            cs,
            info: CardInfo::default(),
        }
    }

    /// Re-clock the shared bus. Always pair with `set_clock(DISPLAY_SPI_HZ)`.
    pub fn set_clock(&mut self, hz: u32) -> Result<(), SdError> {
        self.bus
            .borrow_mut()
            .apply_config(&spi_config(hz))
            .map_err(|_| SdError::Clock)
    }

    /// Full SPI-mode init. Leaves the bus at `DISPLAY_SPI_HZ` on every path.
    pub fn init(&mut self) -> Result<CardInfo, SdError> {
        self.set_clock(INIT_HZ)?;
        let result = self.init_slow();
        self.set_clock(DISPLAY_SPI_HZ)?;
        result
    }

    fn init_slow(&mut self) -> Result<CardInfo, SdError> {
        // >= 74 clocks with CS high to enter native mode.
        self.deselect()?;
        self.xfer(&mut [0xFF; 10])?;

        let mut r1 = 0xFF;
        for _ in 0..10 {
            r1 = self.cmd_session(0, 0, &mut [])?;
            if r1 == 0x01 {
                break;
            }
        }
        if r1 != 0x01 {
            return Err(SdError::NoCard(r1));
        }

        let mut r7 = [0xFF; 4];
        let r1 = self.cmd_session(8, 0x1AA, &mut r7)?;
        let v2 = r1 == 0x01;
        if v2 && (r7[2] & 0x0F != 0x01 || r7[3] != 0xAA) {
            return Err(SdError::BadEcho(r7));
        }

        let start = Instant::now();
        loop {
            self.cmd_session(55, 0, &mut [])?;
            let r1 = self.cmd_session(41, if v2 { 1 << 30 } else { 0 }, &mut [])?;
            match r1 {
                0x00 => break,
                0x01 if start.elapsed() < INIT_TIMEOUT => continue,
                0x01 => return Err(SdError::InitTimeout),
                r1 => return Err(SdError::Cmd { cmd: 41, r1 }),
            }
        }

        let mut high_capacity = false;
        if v2 {
            let mut ocr = [0xFF; 4];
            let r1 = self.cmd_session(58, 0, &mut ocr)?;
            if r1 != 0x00 {
                return Err(SdError::Cmd { cmd: 58, r1 });
            }
            high_capacity = ocr[0] & 0x40 != 0;
        }
        if !high_capacity {
            let r1 = self.cmd_session(16, BLOCK as u32, &mut [])?;
            if r1 != 0x00 {
                return Err(SdError::Cmd { cmd: 16, r1 });
            }
        }
        self.info = CardInfo { v2, high_capacity };
        Ok(self.info)
    }

    /// CMD13: `(R1, R2)`; both zero means idle with no latched errors.
    pub fn status(&mut self) -> Result<(u8, u8), SdError> {
        let mut r2 = [0xFF];
        let r1 = self.cmd_session(13, 0, &mut r2)?;
        Ok((r1, r2[0]))
    }

    pub fn read_block(&mut self, lba: u32, buf: &mut [u8; BLOCK]) -> Result<(), SdError> {
        self.select()?;
        let r = self.read_block_selected(lba, buf);
        self.deselect()?;
        r
    }

    fn read_block_selected(&mut self, lba: u32, buf: &mut [u8; BLOCK]) -> Result<(), SdError> {
        let r1 = self.command(17, self.address(lba))?;
        if r1 != 0x00 {
            return Err(SdError::Cmd { cmd: 17, r1 });
        }
        let start = Instant::now();
        loop {
            match self.byte()? {
                DATA_TOKEN => break,
                0xFF if start.elapsed() < READ_TOKEN_TIMEOUT => {}
                t => return Err(SdError::Token(t)),
            }
        }
        // Reads must clock out 0xFF on MOSI, hence transfer, not `read`.
        buf.fill(0xFF);
        self.xfer(buf)?;
        self.xfer(&mut [0xFF; 2]) // CRC, unchecked (CRC mode off)
    }

    /// Overwrites one physical block. Only reachable with `diag-sd-write`.
    #[cfg_attr(not(feature = "diag-sd-write"), allow(dead_code))]
    pub fn write_block(&mut self, lba: u32, data: &[u8; BLOCK]) -> Result<(), SdError> {
        self.select()?;
        let r = self.write_block_selected(lba, data);
        self.deselect()?;
        r
    }

    #[cfg_attr(not(feature = "diag-sd-write"), allow(dead_code))]
    fn write_block_selected(&mut self, lba: u32, data: &[u8; BLOCK]) -> Result<(), SdError> {
        let r1 = self.command(24, self.address(lba))?;
        if r1 != 0x00 {
            return Err(SdError::Cmd { cmd: 24, r1 });
        }
        self.write(&[0xFF, DATA_TOKEN])?;
        self.write(data)?;
        self.write(&[0xFF, 0xFF])?;
        let resp = self.byte()?;
        if resp & 0x1F != 0x05 {
            return Err(SdError::WriteRejected(resp));
        }
        self.wait_ready(WRITE_BUSY_TIMEOUT)
    }

    // ── Protocol plumbing ──────────────────────────────────────────────────

    fn address(&self, lba: u32) -> u32 {
        if self.info.high_capacity {
            lba
        } else {
            lba * BLOCK as u32
        }
    }

    /// One command in its own CS window, reading `extra` response bytes
    /// (R3/R7/R2 tail) when the card did not report an error.
    fn cmd_session(&mut self, cmd: u8, arg: u32, extra: &mut [u8]) -> Result<u8, SdError> {
        self.select()?;
        let r = self.command(cmd, arg).and_then(|r1| {
            if r1 & 0x7E == 0 && !extra.is_empty() {
                extra.fill(0xFF);
                self.xfer(extra)?;
            }
            Ok(r1)
        });
        self.deselect()?;
        r
    }

    fn command(&mut self, cmd: u8, arg: u32) -> Result<u8, SdError> {
        // Before CMD0 the card's DO may still be high-Z; don't wait on it.
        if cmd != 0 {
            self.wait_ready(WRITE_BUSY_TIMEOUT)?;
        }
        let crc = match cmd {
            0 => 0x95,
            8 => 0x87,
            _ => 0x01,
        };
        let a = arg.to_be_bytes();
        self.write(&[0x40 | cmd, a[0], a[1], a[2], a[3], crc])?;
        for _ in 0..10 {
            let r1 = self.byte()?;
            if r1 & 0x80 == 0 {
                return Ok(r1);
            }
        }
        Err(SdError::Cmd { cmd, r1: 0xFF })
    }

    fn wait_ready(&mut self, timeout: Duration) -> Result<(), SdError> {
        let start = Instant::now();
        while self.byte()? != 0xFF {
            if start.elapsed() >= timeout {
                return Err(SdError::BusyTimeout);
            }
        }
        Ok(())
    }

    fn select(&mut self) -> Result<(), SdError> {
        self.cs.set_low();
        Ok(())
    }

    /// Raise CS, then clock one byte so the card releases MISO.
    fn deselect(&mut self) -> Result<(), SdError> {
        self.cs.set_high();
        self.xfer(&mut [0xFF])
    }

    fn byte(&mut self) -> Result<u8, SdError> {
        let mut b = [0xFF];
        self.xfer(&mut b)?;
        Ok(b[0])
    }

    fn xfer(&mut self, buf: &mut [u8]) -> Result<(), SdError> {
        let mut bus = self.bus.borrow_mut();
        bus.transfer_in_place(buf).map_err(|_| SdError::Spi)?;
        bus.flush().map_err(|_| SdError::Spi)
    }

    fn write(&mut self, buf: &[u8]) -> Result<(), SdError> {
        let mut bus = self.bus.borrow_mut();
        bus.write(buf).map_err(|_| SdError::Spi)?;
        bus.flush().map_err(|_| SdError::Spi)
    }
}
