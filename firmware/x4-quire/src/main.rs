//! Quire firmware for the Xteink X4 — bring-up stage.
//!
//! Shows a splash screen, then a button test: each debounced press updates a
//! readout via partial refresh and logs raw ADC values over USB serial so the
//! resistor-ladder thresholds in `input.rs` can be calibrated.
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
mod input;
#[cfg(feature = "diag")]
mod mem;
#[cfg(feature = "diag")]
mod sdprobe;
mod storage;

use core::fmt::Write;

// The diag build uses no heap but still has to link an allocator.
use esp_alloc as _;

use embedded_graphics::{
    mono_font::{ascii::FONT_10X20, MonoTextStyle},
    pixelcolor::BinaryColor,
    prelude::{Point, Primitive, Size},
    primitives::{PrimitiveStyle, Rectangle},
    text::{Alignment, Text},
    Drawable,
};
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    main,
    time::{Duration, Instant},
};
use esp_println::println;
use static_cell::ConstStaticCell;

use board::{Board, Button};
use display::{Ssd1677, BUFFER_LEN, HEIGHT, WIDTH};

esp_bootloader_esp_idf::esp_app_desc!();

static FRAMEBUFFER: ConstStaticCell<[u8; BUFFER_LEN]> = ConstStaticCell::new([0xFF; BUFFER_LEN]);

/// Heap for `quire-core`; the stack gets what is left (about 100 KB).
#[cfg(not(feature = "diag"))]
const HEAP_BYTES: usize = 160 * 1024;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const RAW_LOG_INTERVAL: Duration = Duration::from_millis(1000);
/// Power the panel's analog supply down after this long without a refresh.
const DISPLAY_IDLE_POWER_OFF: Duration = Duration::from_millis(3000);
/// Clear accumulated ghosting with a full refresh every N partial updates.
const PARTIALS_PER_FULL: u32 = 20;

/// Region (portrait) redrawn on every button press.
const READOUT: Rectangle = Rectangle::new(Point::new(0, 440), Size::new(WIDTH, 160));

#[main]
fn main() -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let board = Board::new(peripherals);

    #[cfg(feature = "diag")]
    diag::run(board, FRAMEBUFFER.take());

    #[cfg(not(feature = "diag"))]
    {
        esp_alloc::heap_allocator!(size: HEAP_BYTES);
        button_test(board)
    }
}

fn button_test(board: Board) -> ! {
    let Board {
        spi_bus,
        display_spi,
        display_pins,
        sd_cs,
        buttons: mut keys,
        delay,
        ..
    } = board;

    let mut epd = Ssd1677::new(
        display_spi,
        display_pins.dc,
        display_pins.rst,
        display_pins.busy,
        delay,
        FRAMEBUFFER.take(),
    );
    epd.init().expect("SSD1677 init");

    // `_card` owns SD_CS and must live as long as the display is in use.
    let (_card, library) = storage::scan_card(spi_bus, sd_cs, delay);
    let mut status = LineBuf::new();
    let _ = match &library {
        Ok(s) => write!(status, "Books found: {}", s.books),
        Err(e) => write!(status, "SD error: {e:?}"),
    };
    println!("quire: {} {library:?}", status.as_str());

    draw_splash(&mut epd, status.as_str());
    draw_readout(&mut epd, None, 0, keys.raw());
    epd.refresh_full().expect("full refresh");
    println!("quire: splash shown, button test running");

    let mut presses: u32 = 0;
    let mut partials: u32 = 0;
    let mut last_refresh: Option<Instant> = None;
    let mut last_log = Instant::now();

    loop {
        let tick = Instant::now();

        let polled = keys.poll();

        // Calibration aid: log every non-idle ladder sample (before any slow
        // display refresh), so a held key's value is captured even if it
        // doesn't decode to a known key.
        let r = keys.raw();
        if r.ladder1 < 4050 || r.ladder2 < 4050 {
            println!("sample: ladder1={} ladder2={}", r.ladder1, r.ladder2);
        }

        for button in polled.into_iter().flatten() {
            presses = presses.wrapping_add(1);
            let raw = keys.raw();
            println!(
                "press #{presses}: {} (ladder1={} ladder2={} power_high={})",
                button.name(),
                raw.ladder1,
                raw.ladder2,
                raw.power_level_high
            );

            draw_readout(&mut epd, Some(button), presses, raw);
            partials += 1;
            let result = if partials >= PARTIALS_PER_FULL {
                partials = 0;
                epd.refresh_full()
            } else {
                epd.refresh_partial(&READOUT)
            };
            if let Err(e) = result {
                println!("display refresh failed: {e:?}");
            }
            last_refresh = Some(Instant::now());
        }

        if last_refresh.is_some_and(|t| t.elapsed() >= DISPLAY_IDLE_POWER_OFF) {
            if let Err(e) = epd.power_off() {
                println!("display power off failed: {e:?}");
            }
            last_refresh = None;
        }

        if last_log.elapsed() >= RAW_LOG_INTERVAL {
            let raw = keys.raw();
            println!(
                "raw: ladder1={} ladder2={} power_high={}",
                raw.ladder1, raw.ladder2, raw.power_level_high
            );
            last_log = Instant::now();
        }

        while tick.elapsed() < POLL_INTERVAL {}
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

fn draw_splash(epd: &mut Epd, status: &str) {
    epd.clear_buffer(BinaryColor::Off);
    let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
    let frame = PrimitiveStyle::with_stroke(BinaryColor::On, 3);
    let cx = (WIDTH / 2) as i32;

    let _ = Rectangle::new(Point::new(16, 16), Size::new(WIDTH - 32, HEIGHT - 32))
        .into_styled(frame)
        .draw(epd);
    let _ = Text::with_alignment("QUIRE", Point::new(cx, 300), ink, Alignment::Center).draw(epd);
    let _ = Text::with_alignment(
        "Xteink X4 bring-up",
        Point::new(cx, 340),
        ink,
        Alignment::Center,
    )
    .draw(epd);
    let _ = Text::with_alignment(
        "Press any button",
        Point::new(cx, 400),
        ink,
        Alignment::Center,
    )
    .draw(epd);
    let _ = Text::with_alignment(status, Point::new(cx, 700), ink, Alignment::Center).draw(epd);
}

fn draw_readout(epd: &mut Epd, button: Option<Button>, presses: u32, raw: board::RawButtons) {
    let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
    let cx = (WIDTH / 2) as i32;
    let mut line = LineBuf::new();

    // Clear only inside the border so the frame survives partial updates.
    let _ = Rectangle::new(
        Point::new(24, READOUT.top_left.y),
        Size::new(WIDTH - 48, READOUT.size.height),
    )
    .into_styled(PrimitiveStyle::with_fill(BinaryColor::Off))
    .draw(epd);

    let _ = write!(line, "Last: {}", button.map_or("-", Button::name));
    let _ =
        Text::with_alignment(line.as_str(), Point::new(cx, 480), ink, Alignment::Center).draw(epd);

    line.clear();
    let _ = write!(line, "Presses: {presses}");
    let _ =
        Text::with_alignment(line.as_str(), Point::new(cx, 520), ink, Alignment::Center).draw(epd);

    line.clear();
    let _ = write!(
        line,
        "ADC1 {}  ADC2 {}  PWR {}",
        raw.ladder1, raw.ladder2, raw.power_level_high as u8
    );
    let _ =
        Text::with_alignment(line.as_str(), Point::new(cx, 560), ink, Alignment::Center).draw(epd);
}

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
