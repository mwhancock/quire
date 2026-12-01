//! The book list and reading screens.
//!
//! Cover grid: Left/Right move one book, Up/Down one row, Select opens, Back
//! switches to the list.
//! List: Up/Down move one book, Left/Right one screen, Select opens, Back
//! switches to the grid.
//! Reading: Right/Down turn forward, Left/Up back, Back returns to the list.
//! Holding Power, or leaving the device idle, switches it off showing the
//! cover of the book last read.

use alloc::{boxed::Box, string::String, vec::Vec};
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
use quire_core::grid::{self, Dir};
use quire_core::epub::{ByteRead, Epub, Shared};
use quire_core::layout::PageItem;
use quire_core::picture::{self, PictureError, Tones};
use quire_core::reader::Reader;
use quire_core::text;

use crate::board::{Board, Button};
use crate::grid_view::{Covers, Indexer};
use crate::last_book::LastBook;
use crate::display::{self, Pending, Ssd1677, HEIGHT, WIDTH};
use crate::power;
use crate::session::Session;
use crate::storage::{self, BookFile, Card};
use crate::{Epd, LineBuf, FRAMEBUFFER};

/// Most books listed, to bound heap use (about 150 bytes each).
const MAX_BOOKS: usize = 512;
const PER_PAGE: usize = 22;
const ROW_H: i32 = 32;
const FIRST_ROW_Y: i32 = 56;
const MARGIN: i32 = 10;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Power the panel's analog supply down after this long without a refresh.
const DISPLAY_IDLE_POWER_OFF: Duration = Duration::from_millis(3000);
/// Clear accumulated ghosting with a half refresh every N screen updates
/// (CrossPoint's default). 21 partials looked bad in VERIFICATION.md DSP-3.
const UPDATES_PER_CLEAN: u32 = 15;

/// Hold the power button this long to switch off.
const POWER_HOLD: Duration = Duration::from_millis(600);
/// Leave this long after a press before caching more covers.
const QUIET_BEFORE_INDEXING: Duration = Duration::from_millis(700);
/// Switch off after this long without a button press.
const IDLE_OFF: Duration = Duration::from_secs(10 * 60);

const SCREEN: Rectangle = Rectangle::new(Point::new(0, 0), Size::new(WIDTH, HEIGHT));

pub(crate) struct Book {
    pub label: String,
    pub dir: Vec<ShortFileName>,
    pub file: ShortFileName,
    pub size: u32,
}

pub fn run(board: Board) -> ! {
    let Board {
        spi_bus,
        display_spi,
        display_pins,
        sd_cs,
        buttons: mut keys,
        delay,
        mut power_latch,
        lpwr,
        ..
    } = board;

    let mut books: Vec<Book> = Vec::new();
    // `_card` owns SD_CS and must live as long as the display is in use.
    let (card, result) = storage::scan_card(spi_bus, sd_cs, delay, &mut |dir, entry| {
        println!("book: {} ({} bytes)", entry.name, entry.size);
        if books.len() < MAX_BOOKS {
            books.push(Book {
                label: booklist::label(entry.name),
                dir: dir.to_vec(),
                file: entry.key.clone(),
                size: entry.size,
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
    // Reopen the book read last, as if Select had been pressed on it.
    let (mut remembered, reopen) = LastBook::load(card.as_ref(), &books);
    let mut selected = reopen.map_or(0, |(index, _)| index);
    let mut grid_shown = true;
    let mut covers = Covers::new();
    // Caches every book's cover in the background.
    let mut indexer = Indexer::new(books.len());
    // Presses seen but not yet acted on.
    let mut presses: Vec<Button> = Vec::new();
    // The open book, or why the last one could not be opened or turned.
    let mut reading: Option<Reading> = match reopen {
        Some((_, true)) => Some(Reading::Opening),
        _ => None,
    };
    // Bumped whenever the screen content changes.
    let mut version: u32 = 1;
    let mut shown: u32 = 0;
    let mut opening = false;
    // Whose cover the sleep screen shows.
    let mut last_read: Option<usize> = None;
    let mut last_press = Instant::now();
    // Since when the power button has been held. It only counts once it has
    // been seen released: it may still be down from switching on.
    let mut power_held: Option<Instant> = None;
    let mut power_armed = false;
    let mut in_flight: Option<(Pending, Instant)> = None;
    let mut partials: u32 = 0;
    let mut powered_since: Option<Instant> = None;

    loop {
        let tick = Instant::now();

        presses.extend(keys.poll().into_iter().flatten());
        for button in presses.drain(..) {
            last_press = Instant::now();
            let raw = keys.raw();
            println!(
                "press: {} (ladder1={} ladder2={} power_high={})",
                button.name(),
                raw.ladder1,
                raw.ladder2,
                raw.power_level_high
            );
            match &mut reading {
                None => {
                    let next = match button {
                        Button::Confirm if !books.is_empty() => {
                            reading = Some(Reading::Opening);
                            version = version.wrapping_add(1);
                            continue;
                        }
                        Button::Back => {
                            grid_shown = !grid_shown;
                            version = version.wrapping_add(1);
                            continue;
                        }
                        _ if grid_shown => {
                            let direction = match button {
                                Button::Left => Dir::Left,
                                Button::Right => Dir::Right,
                                Button::Up => Dir::Up,
                                Button::Down => Dir::Down,
                                _ => continue,
                            };
                            grid::move_selection(selected, books.len(), direction)
                        }
                        _ => {
                            let movement = match button {
                                Button::Up => Move::Up,
                                Button::Down => Move::Down,
                                Button::Left => Move::PageUp,
                                Button::Right => Move::PageDown,
                                _ => continue,
                            };
                            booklist::step(selected, books.len(), PER_PAGE, movement)
                        }
                    };
                    if next != selected {
                        selected = next;
                        version = version.wrapping_add(1);
                    }
                }
                Some(state) => match button {
                    Button::Back => {
                        if let Reading::Open(session) = state {
                            session.save();
                        }
                        reading = None;
                        version = version.wrapping_add(1);
                    }
                    Button::Right | Button::Down | Button::Left | Button::Up => {
                        let Reading::Open(session) = state else {
                            continue;
                        };
                        let started = Instant::now();
                        let turned = if matches!(button, Button::Right | Button::Down) {
                            session.reader.forward()
                        } else {
                            session.reader.back()
                        };
                        match turned {
                            Ok(true) => {
                                session.turned();
                                version = version.wrapping_add(1);
                            }
                            Ok(false) => {}
                            Err(e) => {
                                println!("page turn failed: {e:?}");
                                *state = Reading::Failed("Could not read this page");
                                version = version.wrapping_add(1);
                            }
                        }
                        log_cost("turn", started);
                    }
                    _ => {}
                },
            }
        }

        if keys.raw().power_level_high {
            power_armed = true;
            power_held = None;
        } else if power_armed {
            power_held.get_or_insert_with(Instant::now);
        }
        // Covers are cached while the library is on screen: a book being read
        // needs the memory.
        let indexing =
            reading.is_none() && card.is_some() && (!indexer.done() || covers.missing());
        // Left alone, finish caching before switching off.
        if power_held.is_some_and(|t| t.elapsed() >= POWER_HOLD)
            || (!indexing && last_press.elapsed() >= IDLE_OFF)
        {
            break;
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
        } else if shown != version {
            // Pages with pictures are shown in four gray levels.
            if let Some(Reading::Open(session)) = &mut reading {
                if has_picture(&session.reader) {
                    match show_gray(&mut epd, &mut session.reader) {
                        Ok(p) => in_flight = Some((p, Instant::now())),
                        Err(e) => println!("gray refresh failed: {e:?}"),
                    }
                    // The panel stays powered; the next update is a clean.
                    powered_since = Some(Instant::now());
                    partials = 0;
                    shown = version;
                    continue;
                }
            }
            match &mut reading {
                None if grid_shown && message.as_str().is_empty() => {
                    covers.show_page(card.as_ref(), &books, grid::page_of(selected));
                    covers.draw(&mut epd, &books, selected, indexer.progress());
                }
                None => draw_list(&mut epd, &books, selected, message.as_str()),
                Some(Reading::Open(session)) => draw_page(&mut epd, &mut session.reader, false),
                Some(Reading::Opening) => {
                    draw_notice(&mut epd, &books[selected].label, "Opening...");
                    opening = true;
                }
                Some(Reading::Failed(why)) => draw_notice(&mut epd, &books[selected].label, why),
            }
            // The first frame is a full refresh, every Nth after it a half
            // refresh. Both power the panel down themselves.
            let first = shown == 0;
            let started = if first || partials + 1 >= UPDATES_PER_CLEAN {
                partials = 0;
                powered_since = None;
                if first {
                    epd.start_full().map(Some)
                } else {
                    epd.start_half().map(Some)
                }
            } else {
                partials += 1;
                powered_since = Some(Instant::now());
                epd.start_partial(&SCREEN)
            };
            match started {
                Ok(p) => in_flight = p.map(|p| (p, Instant::now())),
                Err(e) => println!("display refresh failed: {e:?}"),
            }
            shown = version;
        } else if indexing && last_press.elapsed() >= QUIET_BEFORE_INDEXING {
            // One book at a time while the screen is idle. A press abandons
            // the work and is acted on first.
            let mut sampled = Instant::now();
            let mut keep_going = || {
                if sampled.elapsed() >= POLL_INTERVAL {
                    sampled = Instant::now();
                    presses.extend(keys.poll().into_iter().flatten());
                }
                presses.is_empty()
            };
            let was_missing = covers.missing();
            indexer.step(card.as_ref(), &books, &mut covers, &mut keep_going);
            // Redraw once, when the whole page is ready.
            if grid_shown && was_missing && !covers.missing() {
                version = version.wrapping_add(1);
            }
        } else if powered_since.is_some_and(|t| t.elapsed() >= DISPLAY_IDLE_POWER_OFF) {
            powered_since = None;
            match epd.start_power_off() {
                Ok(p) => in_flight = p.map(|p| (p, Instant::now())),
                Err(e) => println!("display power off failed: {e:?}"),
            }
        }

        if let Some(Reading::Open(session)) = &mut reading {
            session.tick();
        }

        // Load while the panel shows "Opening..."; nothing is drawn here.
        if opening {
            opening = false;
            // Reading needs the memory more than the grid does.
            covers = Covers::new();
            last_read = Some(selected);
            reading = Some(match &card {
                Some(card) => open_book(card, &books[selected]),
                None => Reading::Failed("No SD card"),
            });
            if matches!(reading, Some(Reading::Open(_))) {
                remembered.opened(card.as_ref(), &books[selected]);
            }
            version = version.wrapping_add(1);
        }

        // Spend the rest of the tick getting pages ready ahead of the reader.
        if let Some(Reading::Open(session)) = &mut reading {
            session.fill(|| tick.elapsed() >= POLL_INTERVAL);
        }
        while tick.elapsed() < POLL_INTERVAL {}
    }

    // ── Switching off ──────────────────────────────────────────────────────
    if let Some((pending, _)) = in_flight.take() {
        let _ = epd.finish(pending);
    }
    if let Some(Reading::Open(session)) = &mut reading {
        session.save();
    }
    // Closes the book, freeing its memory for the cover.
    drop(reading);
    let book = last_read.and_then(|i| books.get(i));
    let shown_cover = match (&card, book) {
        (Some(card), Some(book)) => show_cover(&mut epd, card, book),
        _ => false,
    };
    if !shown_cover {
        let title = book.map_or("QUIRE", |b| b.label.as_str());
        draw_sleep_text(&mut epd, title);
        if let Err(e) = epd.refresh_full() {
            println!("display refresh failed: {e:?}");
        }
    }
    if let Err(e) = epd.sleep() {
        println!("display sleep failed: {e:?}");
    }
    power::off(keys.power_pin(), &mut power_latch, lpwr)
}

/// Fill the screen with the book's cover in four gray levels. `false` if it
/// has none that can be drawn.
fn show_cover(epd: &mut Epd, card: &Card, book: &Book) -> bool {
    let Ok(file) = card.open(&book.dir, &book.file) else {
        return false;
    };
    let Ok(mut epub) = Epub::open(file) else {
        return false;
    };
    let Some(path) = epub
        .metadata
        .cover
        .clone()
        .filter(|p| picture::is_jpeg_name(p))
    else {
        return false;
    };
    let area = Rectangle::new(Point::new(0, 0), Size::new(WIDTH, HEIGHT));
    let started = Instant::now();
    for high in [false, true] {
        epd.clear_buffer(BinaryColor::Off);
        let Ok(entry) = epub.open_entry(&path) else {
            return false;
        };
        if draw_picture(epd, entry, area, high).is_err() {
            return false;
        }
        if let Err(e) = epd.write_gray_plane(high) {
            println!("display write failed: {e:?}");
            return false;
        }
    }
    let result = epd.start_gray().and_then(|pending| epd.finish(pending));
    println!("cover: {result:?} in {} ms", started.elapsed().as_millis());
    result.is_ok()
}

fn draw_sleep_text(epd: &mut Epd, title: &str) {
    epd.clear_buffer(BinaryColor::Off);
    let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
    let cx = (WIDTH / 2) as i32;
    for (text, y) in [(title, 380), ("sleeping", 420)] {
        let _ = Text::with_alignment(text, Point::new(cx, y), ink, Alignment::Center).draw(epd);
    }
}

enum Reading<'a> {
    Opening,
    Open(Box<Session<'a>>),
    Failed(&'static str),
}

fn open_book<'a>(card: &'a Card, book: &Book) -> Reading<'a> {
    println!("open: {}", book.label);
    let started = Instant::now();
    let session = card
        .open(&book.dir, &book.file)
        .map_err(|e| {
            println!("open failed: {e:?}");
            "Could not read the file"
        })
        .and_then(|file| Session::open(card, file));
    log_cost("open", started);
    match session {
        Ok(session) => Reading::Open(Box::new(session)),
        Err(why) => Reading::Failed(why),
    }
}

fn log_cost(what: &str, started: Instant) {
    println!(
        "{what}: {} ms, heap free {} B",
        started.elapsed().as_millis(),
        esp_alloc::HEAP.free()
    );
}

fn draw_list(epd: &mut Epd, books: &[Book], selected: usize, message: &str) {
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

fn draw_notice(epd: &mut Epd, title: &str, notice: &str) {
    epd.clear_buffer(BinaryColor::Off);
    let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
    let cx = (WIDTH / 2) as i32;
    for (text, y) in [(title, 360), (notice, 400), ("Back: book list", 760)] {
        let _ = Text::with_alignment(text, Point::new(cx, y), ink, Alignment::Center).draw(epd);
    }
}

fn has_picture(reader: &Reader<Shared<BookFile<'_>>>) -> bool {
    reader.current().is_some_and(|page| {
        page.items.iter().any(|item| {
            matches!(item, PageItem::Image { path, .. } if picture::is_jpeg_name(path))
        })
    })
}

/// Send the page as two bit planes and start the gray refresh.
fn show_gray(
    epd: &mut Epd,
    reader: &mut Reader<Shared<BookFile<'_>>>,
) -> Result<Pending, display::Error<impl core::fmt::Debug>> {
    let started = Instant::now();
    for high in [false, true] {
        draw_page(epd, reader, high);
        epd.write_gray_plane(high)?;
    }
    let pending = epd.start_gray();
    println!("gray page prepared in {} ms", started.elapsed().as_millis());
    pending
}

/// `high` selects the bit of each picture pixel's level to draw.
fn draw_page(epd: &mut Epd, reader: &mut Reader<Shared<BookFile<'_>>>, high: bool) {
    /// Baseline of the 10x20 font within a `LINE_H` line.
    const BASELINE: i32 = 17;

    epd.clear_buffer(BinaryColor::Off);
    let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
    // A copy, so pictures can be read from the book while drawing.
    let Some(page) = reader.current().cloned() else {
        return;
    };

    for item in &page.items {
        match item {
            PageItem::Line { x, y, bold, text } => {
                let text = text::to_glyphs(text);
                let at = Point::new((*x).into(), i32::from(*y) + BASELINE);
                let _ = Text::new(&text, at, ink).draw(epd);
                if *bold {
                    // No bold face at this size: strike twice.
                    let _ = Text::new(&text, at + Point::new(1, 0), ink).draw(epd);
                }
            }
            PageItem::Image { x, y, w, h, path } => {
                let at = Point::new((*x).into(), (*y).into());
                let size = Size::new((*w).into(), (*h).into());
                let area = Rectangle::new(at, size);
                if !draw_page_picture(epd, reader, path, area, high) {
                    draw_placeholder(epd, area);
                }
            }
        }
    }

    // No footer over a picture that reaches into it.
    let covered = page.items.iter().any(|item| {
        matches!(item, PageItem::Image { y, h, .. } if u32::from(y + h) > HEIGHT - 28)
    });
    if covered {
        return;
    }

    let mut footer = LineBuf::new();
    let _ = write!(
        footer,
        "part {}/{}   page {}",
        reader.chapter() + 1,
        reader.chapter_count(),
        reader.page() + 1
    );
    // The total is known once the chapter has been laid out to its end.
    if let Some(total) = reader.page_count() {
        let _ = write!(footer, "/{total}");
    }
    let _ = Text::with_alignment(
        footer.as_str(),
        Point::new((WIDTH / 2) as i32, HEIGHT as i32 - 8),
        ink,
        Alignment::Center,
    )
    .draw(epd);
}

/// Decode a picture on a page straight into the framebuffer. `false` if it
/// cannot be.
fn draw_page_picture(
    epd: &mut Epd,
    reader: &mut Reader<Shared<BookFile<'_>>>,
    path: &str,
    area: Rectangle,
    high: bool,
) -> bool {
    /// Free heap needed to also decompress a picture while decoding it.
    const INFLATE_HEADROOM: usize = 64 * 1024;

    if !picture::is_jpeg_name(path) {
        return false;
    }
    let book = reader.epub();
    if book.is_deflated(path) != Ok(false) && esp_alloc::HEAP.free() < INFLATE_HEADROOM {
        println!("picture skipped: not enough memory");
        return false;
    }
    let Ok(entry) = book.open_entry(path) else {
        return false;
    };
    draw_picture(epd, entry, area, high).is_ok()
}

/// Draw one bit plane of a JPEG, fitted and centred in `area`.
fn draw_picture(
    epd: &mut Epd,
    entry: impl ByteRead,
    area: Rectangle,
    high: bool,
) -> Result<(), PictureError> {
    let (at, size) = (area.top_left, area.size);
    let started = Instant::now();
    let result = picture::draw_jpeg(
        entry,
        size.width as u16,
        size.height as u16,
        Tones::Four,
        &mut |x, y, level| {
            // A set bit is white in the framebuffer.
            let colour = if level >> u8::from(high) & 1 == 0 {
                BinaryColor::On
            } else {
                BinaryColor::Off
            };
            let (x, y) = (at.x + i32::from(x), at.y + i32::from(y));
            epd.set_pixel(x as u32, y as u32, colour);
        },
    );
    println!(
        "picture: {}x{} {result:?} in {} ms",
        size.width,
        size.height,
        started.elapsed().as_millis()
    );
    result
}

fn draw_placeholder(epd: &mut Epd, area: Rectangle) {
    let outline = PrimitiveStyle::with_stroke(BinaryColor::On, 1);
    let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
    let _ = area.into_styled(outline).draw(epd);
    let _ = Text::with_alignment("[image]", area.center(), ink, Alignment::Center).draw(epd);
}
