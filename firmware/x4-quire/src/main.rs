//! Quire firmware for the Xteink X4.
//!
//! Scans the SD card and shows the book list. Button presses are logged over
//! USB serial.
//!
//! Built with `--features diag`, it runs the on-device verification suite
//! from VERIFICATION.md instead (`diag.rs`).

#![no_std]
#![no_main]
// The bring-up screens below are unused in diag builds and vice versa.
#![cfg_attr(feature = "diag", allow(dead_code))]

mod board;
#[cfg(feature = "diag")]
mod diag;
mod display;
mod gray_lut;
mod grid_view;
mod last_book;
mod input;
mod library_screen;
mod power;
mod progress;
#[cfg(feature = "diag")]
mod mem;
#[cfg(feature = "diag")]
mod sdprobe;
mod session;
mod storage;

extern crate alloc;

use core::fmt::Write;

// The diag build uses no heap but still has to link an allocator.
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{clock::CpuClock, main};
use static_cell::ConstStaticCell;

use board::Board;
use display::{Ssd1677, BUFFER_LEN};

esp_bootloader_esp_idf::esp_app_desc!();

static FRAMEBUFFER: ConstStaticCell<[u8; BUFFER_LEN]> = ConstStaticCell::new([0xFF; BUFFER_LEN]);

/// Heap for `quire-core`; the stack gets what is left (about 70 KB).
#[cfg(not(feature = "diag"))]
const HEAP_BYTES: usize = 192 * 1024;

#[main]
fn main() -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let board = Board::new(peripherals);

    #[cfg(feature = "diag")]
    diag::run(board, FRAMEBUFFER.take());

    #[cfg(not(feature = "diag"))]
    {
        esp_alloc::heap_allocator!(size: HEAP_BYTES);
        library_screen::run(board)
    }
}

pub(crate) type Epd = Ssd1677<
    'static,
    board::SharedSpiDevice,
    esp_hal::gpio::Output<'static>,
    esp_hal::gpio::Output<'static>,
    esp_hal::gpio::Input<'static>,
    esp_hal::delay::Delay,
>;

/// Fixed-size stack string for formatting short display lines without alloc.
pub(crate) struct LineBuf {
    buf: [u8; 48],
    len: usize,
}

impl LineBuf {
    pub(crate) const fn new() -> Self {
        Self {
            buf: [0; 48],
            len: 0,
        }
    }

    #[allow(dead_code)] // used by the diag build
    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn as_str(&self) -> &str {
        // Only whole `&str` fragments are ever appended (truncation is on a
        // char boundary below), so this is always valid UTF-8.
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl Write for LineBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.buf.len() - self.len;
        let mut n = s.len().min(room);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}
