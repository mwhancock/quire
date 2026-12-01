//! One open book: the reader, and saving its position.

use esp_hal::time::{Duration, Instant};
use esp_println::println;
use quire_core::cache::ReadingProgress;
use quire_core::epub::{Epub, Shared};
use quire_core::layout::LayoutConfig;
use quire_core::reader::Reader;
use quire_core::store;

use crate::progress::ProgressStore;
use crate::storage::{BookFile, Card};

/// Save once no page has been turned for this long. Keeps card writes out of
/// the way of quick page turns; at most this much is lost on power-off.
const SAVE_AFTER_IDLE: Duration = Duration::from_millis(2000);

/// A background step this slow is logged.
const SLOW_STEP_MS: u64 = 40;

pub struct Session<'a> {
    pub reader: Reader<Shared<BookFile<'a>>>,
    card: &'a Card,
    /// `None` if the card's saved state could not be read: never overwrite it.
    progress: Option<ProgressStore>,
    saved: Option<(usize, usize, u32)>,
    last_turn: Option<Instant>,
}

impl<'a> Session<'a> {
    /// Open at the saved position. The error is a message for the screen.
    pub fn open(card: &'a Card, mut file: BookFile<'a>) -> Result<Self, &'static str> {
        let id = store::book_id(&mut file).map_err(|e| {
            println!("book id failed: {e:?}");
            "Could not read the file"
        })?;
        let (progress, saved) = match card.load_progress(id) {
            Ok((progress, saved)) => (Some(progress), saved),
            Err(e) => {
                println!("progress unreadable: {e:?} (not saving this book)");
                (None, None)
            }
        };
        println!("progress: {saved:?}");

        let cfg = LayoutConfig::default();
        let reader = Epub::open(Shared::new(file))
            .map_err(Into::into)
            .and_then(|epub| match saved {
                Some(p) => {
                    Reader::resume(epub, cfg, p.chapter.into(), p.page.into(), p.offset)
                }
                None => Reader::new(epub, cfg),
            })
            .map_err(|e| {
                println!("open failed: {e:?}");
                "Could not open this book"
            })?;

        // Opening alone changes nothing, so nothing is written yet.
        let saved = reader.position();
        Ok(Self {
            reader,
            card,
            progress,
            saved,
            last_turn: None,
        })
    }

    pub fn turned(&mut self) {
        self.last_turn = Some(Instant::now());
    }

    /// Prepare pages ahead until `deadline` passes or enough are ready.
    pub fn fill(&mut self, deadline: impl Fn() -> bool) {
        while !deadline() {
            let started = Instant::now();
            let more = self.reader.work();
            // Buttons are not read during a step; note any slow one.
            let ms = started.elapsed().as_millis();
            if ms >= SLOW_STEP_MS {
                println!("fill: one step took {ms} ms ({} ahead)", self.reader.ahead());
            }
            if !more {
                break;
            }
        }
    }

    /// Call regularly; saves after a pause in reading.
    pub fn tick(&mut self) {
        if self.last_turn.is_some_and(|t| t.elapsed() >= SAVE_AFTER_IDLE) {
            self.save();
        }
    }

    /// Save now if the position changed. Also call before closing.
    pub fn save(&mut self) {
        self.last_turn = None;
        let position = self.reader.position();
        if position == self.saved {
            return;
        }
        let (Some((chapter, page, offset)), Some(progress)) = (position, &mut self.progress)
        else {
            return;
        };
        let (Ok(chapter), Ok(page)) = (u16::try_from(chapter), u16::try_from(page)) else {
            return;
        };
        let started = Instant::now();
        let record = ReadingProgress {
            chapter,
            page,
            offset,
            dirty_sync: true,
        };
        match self.card.save_progress(progress, &record) {
            Ok(()) => {
                self.saved = position;
                println!(
                    "saved: part {chapter} page {page} in {} ms",
                    started.elapsed().as_millis()
                );
            }
            Err(e) => println!("save failed: {e:?}"),
        }
    }
}
