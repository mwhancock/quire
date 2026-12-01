//! The cover grid: 3x3 thumbnails cached on the card, and the background work
//! that fills the cache.

use alloc::vec::Vec;
use core::fmt::Write;

use embedded_graphics::{
    mono_font::{iso_8859_1::FONT_10X20, MonoTextStyle},
    pixelcolor::BinaryColor,
    prelude::{Point, Primitive, Size},
    primitives::{PrimitiveStyle, Rectangle},
    text::{Alignment, Text},
    Drawable,
};
use esp_hal::time::Instant;
use esp_println::println;
use quire_core::cache::{CoverThumb, COVER_H, COVER_W};
use quire_core::epub::EpubError;
use quire_core::grid;
use quire_core::thumbs;

use crate::display::WIDTH;
use crate::last_book::path_of;
use crate::library_screen::Book;
use crate::storage::Card;
use crate::{Epd, LineBuf};

/// Largest cached record: header and path plus the thumbnail.
const MAX_RECORD: usize = 6 + 255 + CoverThumb::ENCODED_LEN;
/// Names the book being worked on, so one that crashes the device is not
/// attempted again.
const BUSY_FILE: &str = "BUSY.BIN";

fn load(card: &Card, book: &Book) -> Option<CoverThumb> {
    let path = path_of(book);
    let name = thumbs::file_name(&path, book.size);
    let record = card.load_thumb(&name, MAX_RECORD).ok().flatten()?;
    thumbs::decode(&record, &path, book.size)
}

fn save(card: &Card, book: &Book, thumb: &CoverThumb) {
    let path = path_of(book);
    let name = thumbs::file_name(&path, book.size);
    if let Err(e) = card.save_thumb(&name, &thumbs::encode(&path, book.size, thumb)) {
        println!("saving cover failed: {e:?}");
    }
}

/// The thumbnails of one grid page (about 31 KB).
pub struct Covers {
    page: Option<usize>,
    /// One per occupied slot; `None` until it is cached.
    slots: Vec<Option<CoverThumb>>,
}

impl Covers {
    pub fn new() -> Self {
        Self {
            page: None,
            slots: Vec::new(),
        }
    }

    /// Switch to `page`, loading whatever the card already has.
    pub fn show_page(&mut self, card: Option<&Card>, books: &[Book], page: usize) {
        if self.page == Some(page) {
            return;
        }
        // Free the old page before reading the new one.
        self.slots = Vec::new();
        self.page = Some(page);
        let started = Instant::now();
        for book in &books[grid::page_range(books.len(), page)] {
            self.slots.push(card.and_then(|card| load(card, book)));
        }
        println!(
            "grid: page {page}, {}/{} cached, {} ms",
            self.slots.iter().flatten().count(),
            self.slots.len(),
            started.elapsed().as_millis()
        );
    }

    pub fn missing(&self) -> bool {
        self.slots.iter().any(Option::is_none)
    }

    /// Index of the first book on this page still without a cover.
    fn first_missing(&self, total: usize) -> Option<usize> {
        let slot = self.slots.iter().position(Option::is_none)?;
        Some(grid::page_range(total, self.page?).start + slot)
    }

    /// Record the cover of book `index`, if it is on this page.
    fn put(&mut self, total: usize, index: usize, thumb: CoverThumb) {
        let Some(page) = self.page else {
            return;
        };
        let range = grid::page_range(total, page);
        if range.contains(&index) {
            if let Some(slot) = self.slots.get_mut(index - range.start) {
                *slot = Some(thumb);
            }
        }
    }

    /// `progress` is `(done, total)` while covers are still being cached.
    pub fn draw(
        &self,
        epd: &mut Epd,
        books: &[Book],
        selected: usize,
        progress: Option<(usize, usize)>,
    ) {
        epd.clear_buffer(BinaryColor::Off);
        let ink = MonoTextStyle::new(&FONT_10X20, BinaryColor::On);
        let outline = PrimitiveStyle::with_stroke(BinaryColor::On, 1);
        let first = grid::page_range(books.len(), grid::page_of(selected)).start;

        for (slot, thumb) in self.slots.iter().enumerate() {
            let (left, top) = grid::slot_origin(slot);
            let origin = Point::new(left as i32, top as i32);
            let area = Rectangle::new(origin, Size::new(COVER_W as u32, COVER_H as u32));
            match thumb {
                Some(thumb) => {
                    for y in 0..COVER_H {
                        for x in 0..COVER_W {
                            if thumb.get(x, y) {
                                epd.set_pixel((left + x) as u32, (top + y) as u32, BinaryColor::On);
                            }
                        }
                    }
                }
                None => {
                    let _ = Text::with_alignment("...", area.center(), ink, Alignment::Center)
                        .draw(epd);
                }
            }
            let _ = area.into_styled(outline).draw(epd);
            if first + slot == selected {
                // A heavy frame just outside the cover.
                let frame = Rectangle::new(
                    origin - Point::new(7, 7),
                    Size::new(COVER_W as u32 + 14, COVER_H as u32 + 14),
                );
                let _ = frame
                    .into_styled(PrimitiveStyle::with_stroke(BinaryColor::On, 5))
                    .draw(epd);
            }
        }

        let cx = (WIDTH / 2) as i32;
        if let Some(book) = books.get(selected) {
            let _ = Text::with_alignment(&book.label, Point::new(cx, 730), ink, Alignment::Center)
                .draw(epd);
        }
        let mut footer = LineBuf::new();
        let _ = write!(
            footer,
            "{}/{}",
            grid::page_of(selected) + 1,
            grid::page_count(books.len())
        );
        if let Some((done, total)) = progress {
            let _ = write!(footer, "   caching covers {done}/{total}");
        }
        let _ = Text::with_alignment(footer.as_str(), Point::new(cx, 775), ink, Alignment::Center)
            .draw(epd);
    }
}

/// Works through the library making any missing thumbnail, the page on screen
/// first. Books added to the card are picked up by the scan at start-up.
pub struct Indexer {
    /// Books before this one are dealt with.
    next: usize,
    total: usize,
    checked_for_crash: bool,
}

impl Indexer {
    pub fn new(total: usize) -> Self {
        Self {
            next: 0,
            total,
            checked_for_crash: false,
        }
    }

    pub fn done(&self) -> bool {
        self.next >= self.total
    }

    pub fn progress(&self) -> Option<(usize, usize)> {
        (!self.done()).then_some((self.next, self.total))
    }

    /// Deal with one book. `keep_going` is asked often; `false` abandons it.
    pub fn step(
        &mut self,
        card: Option<&Card>,
        books: &[Book],
        covers: &mut Covers,
        keep_going: &mut dyn FnMut() -> bool,
    ) {
        let Some(card) = card else {
            return;
        };
        if !self.checked_for_crash {
            self.checked_for_crash = true;
            recover(card, books);
        }
        let index = covers.first_missing(books.len()).unwrap_or(self.next);
        let Some(book) = books.get(index) else {
            return;
        };

        let thumb = match load(card, book) {
            Some(thumb) => thumb,
            None => match generate(card, book, keep_going) {
                Some(thumb) => thumb,
                // Abandoned for a press: try again later.
                None => return,
            },
        };
        covers.put(books.len(), index, thumb);
        if index == self.next {
            self.next += 1;
            if self.done() {
                println!("covers: all {} cached", self.total);
            }
        }
    }
}

/// Make and cache one thumbnail. `None` if `keep_going` stopped it.
fn generate(
    card: &Card,
    book: &Book,
    keep_going: &mut dyn FnMut() -> bool,
) -> Option<CoverThumb> {
    let started = Instant::now();
    let mark = |path: &str| {
        if let Err(e) = card.save_thumb(BUSY_FILE, path.as_bytes()) {
            println!("cover marker failed: {e:?}");
        }
    };
    mark(&path_of(book));
    let made = card
        .open(&book.dir, &book.file)
        .ok()
        .map(|file| thumbs::make(file, keep_going));
    mark("");

    let thumb = match made {
        Some(Ok(Some(thumb))) => {
            save(card, book, &thumb);
            thumb
        }
        Some(Ok(None)) => return None,
        // The card failed: show a stand-in, and try again another time.
        None | Some(Err(EpubError::Io)) => grid::fallback_cover(&book.label, ""),
        // The book itself is the problem: that will not change.
        Some(Err(e)) => {
            println!("cover: {} unreadable: {e:?}", book.label);
            let thumb = grid::fallback_cover(&book.label, "");
            save(card, book, &thumb);
            thumb
        }
    };
    println!(
        "cover: {} in {} ms, heap free {} B",
        book.label,
        started.elapsed().as_millis(),
        esp_alloc::HEAP.free()
    );
    Some(thumb)
}

/// If the last run died while making a cover, give that book a text cover.
fn recover(card: &Card, books: &[Book]) {
    let Ok(Some(path)) = card.load_thumb(BUSY_FILE, 255) else {
        return;
    };
    let crashed = books.iter().find(|b| path_of(b).as_bytes() == path);
    if let Some(book) = crashed {
        println!("cover: {} failed last time, using its title", book.label);
        save(card, book, &grid::fallback_cover(&book.label, ""));
        let _ = card.save_thumb(BUSY_FILE, b"");
    }
}
