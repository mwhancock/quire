//! The book list: Up/Down move one book, Left/Right move one screen.

use alloc::{string::String, vec::Vec};
use core::fmt::Write;

use embedded_graphics::{
    mono_font::{iso_8859_1::FONT_10X20, MonoTextStyle},
    pixelcolor::BinaryColor,
    prelude::{Point, Primitive, Size},
    primitives::{PrimitiveStyle, Rectangle},
    text::{Alignment, Text},
    Drawable,
};
use embedded_sdmmc::ShortFileName;
use esp_hal::time::{Duration, Instant};
use esp_println::println;
use quire_core::booklist::{self, Move};

use crate::board::{Board, Button};
use crate::display::{Pending, Ssd1677, HEIGHT, WIDTH};
use crate::{storage, Epd, LineBuf, FRAMEBUFFER};

/// Most books listed, to bound heap use (about 150 bytes each).
const MAX_BOOKS: usize = 512;
const PER_PAGE: usize = 22;
const ROW_H: i32 = 32;
const FIRST_ROW_Y: i32 = 56;
const MARGIN: i32 = 10;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Power the panel's analog supply down after this long without a refresh.
const DISPLAY_IDLE_POWER_OFF: Duration = Duration::from_millis(3000);
/// Clear accumulated ghosting with a full refresh every N partial updates.
/// 20 was judged unacceptable on hardware (VERIFICATION.md DSP-3).
const PARTIALS_PER_FULL: u32 = 10;

const SCREEN: Rectangle = Rectangle::new(Point::new(0, 0), Size::new(WIDTH, HEIGHT));

#[allow(dead_code)] // `dir` and `file` are for opening books, the next step
struct Book {
    label: String,
    dir: Vec<ShortFileName>,
    file: ShortFileName,
}

pub fn run(board: Board) -> ! {
    let Board {
        spi_bus,
        display_spi,
        display_pins,
        sd_cs,
        buttons: mut keys,
        delay,
        ..
    } = board;

    let mut books: Vec<Book> = Vec::new();
    // `_card` owns SD_CS and must live as long as the display is in use.
    let (_card, result) = storage::scan_card(spi_bus, sd_cs, delay, &mut |dir, entry| {
        println!("book: {} ({} bytes)", entry.name, entry.size);
        if books.len() < MAX_BOOKS {
            books.push(Book {
                label: booklist::label(entry.name),
                dir: dir.to_vec(),
                file: entry.key.clone(),
            });
        }
    });
    books.sort_by_cached_key(|b| b.label.to_lowercase());
    println!("quire: scan {result:?}, listing {}", books.len());

    let mut epd = Ssd1677::new(
        display_spi,
        display_pins.dc,
        display_pins.rst,
        display_pins.busy,
        delay,
        FRAMEBUFFER.take(),
    );
    epd.init().expect("SSD1677 init");

    let mut message = LineBuf::new();
    let _ = match &result {
        Err(e) => write!(message, "SD error: {e:?}"),
        Ok(_) if books.is_empty() => write!(message, "No .epub files found"),
        Ok(_) => Ok(()),
    };

    // The panel takes 0.5 s (partial) to 4 s (full) per refresh, so it is
    // never waited on: buttons keep being sampled, and every move made in the
    // meantime is shown by the next refresh.
    let mut selected = 0;
    let mut shown = None;
    let mut in_flight: Option<(Pending, Instant)> = None;
    let mut partials: u32 = 0;
    let mut powered_since: Option<Instant> = None;

    loop {
        let tick = Instant::now();

        for button in keys.poll().into_iter().flatten() {
            let raw = keys.raw();
            println!(
                "press: {} (ladder1={} ladder2={} power_high={})",
                button.name(),
                raw.ladder1,
                raw.ladder2,
                raw.power_level_high
            );
            let movement = match button {
                Button::Up => Move::Up,
                Button::Down => Move::Down,
                Button::Left => Move::PageUp,
                Button::Right => Move::PageDown,
                // Opening a book comes next.
                Button::Confirm | Button::Back | Button::Power => continue,
            };
            selected = booklist::step(selected, books.len(), PER_PAGE, movement);
        }

        if let Some((pending, started)) = in_flight.take() {
            let busy = epd.is_busy().unwrap_or(true);
            let timeout = Duration::from_millis(pending.timeout_ms().into());
            if busy && started.elapsed() < timeout {
                in_flight = Some((pending, started));
            } else {
                // Returns at once unless the panel is stuck.
                if let Err(e) = epd.finish(pending) {
                    println!("display refresh failed: {e:?}");
                }
                powered_since = powered_since.map(|_| Instant::now());
            }
        } else if shown != Some(selected) {
            draw(&mut epd, &books, selected, message.as_str());
            // The first frame, and every Nth after it, is a full refresh.
            let full = shown.is_none() || partials + 1 >= PARTIALS_PER_FULL;
            let started = if full {
                partials = 0;
                powered_since = None; // a full refresh powers itself down
                epd.start_full().map(Some)
            } else {
                partials += 1;
                powered_since = Some(Instant::now());
                epd.start_partial(&SCREEN)
            };
            match started {
                Ok(p) => in_flight = p.map(|p| (p, Instant::now())),
                Err(e) => println!("display refresh failed: {e:?}"),
            }
            shown = Some(selected);
        } else if powered_since.is_some_and(|t| t.elapsed() >= DISPLAY_IDLE_POWER_OFF) {
            powered_since = None;
            match epd.start_power_off() {
                Ok(p) => in_flight = p.map(|p| (p, Instant::now())),
                Err(e) => println!("display power off failed: {e:?}"),
            }
        }

        while tick.elapsed() < POLL_INTERVAL {}
    }
}

fn draw(epd: &mut Epd, books: &[Book], selected: usize, message: &str) {
    epd.clear_buffer(BinaryColor::Off);
    let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
    let paper = MonoTextStyle::new(&FONT_10X20, BinaryColor::Off);
    let fill = PrimitiveStyle::with_fill(BinaryColor::On);
    let cx = (WIDTH / 2) as i32;

    let mut header = LineBuf::new();
    let pages = books.len().div_ceil(PER_PAGE).max(1);
    let _ = write!(
        header,
        "QUIRE  {} books  {}/{pages}",
        books.len(),
        selected / PER_PAGE + 1
    );
    let _ = Text::with_alignment(header.as_str(), Point::new(cx, 28), ink, Alignment::Center)
        .draw(epd);
    let _ = Rectangle::new(Point::new(0, 42), Size::new(WIDTH, 2))
        .into_styled(fill)
        .draw(epd);

    if !message.is_empty() {
        let _ = Text::with_alignment(message, Point::new(cx, 400), ink, Alignment::Center)
            .draw(epd);
    }

    let first = selected / PER_PAGE * PER_PAGE;
    for (row, (i, book)) in books
        .iter()
        .enumerate()
        .skip(first)
        .take(PER_PAGE)
        .enumerate()
    {
        let top = FIRST_ROW_Y + row as i32 * ROW_H;
        let style = if i == selected {
            let _ = Rectangle::new(Point::new(0, top), Size::new(WIDTH, ROW_H as u32))
                .into_styled(fill)
                .draw(epd);
            paper
        } else {
            ink
        };
        let _ = Text::new(&book.label, Point::new(MARGIN, top + 22), style).draw(epd);
    }
}
