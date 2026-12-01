//! Page-by-page reading through a sliding window of laid-out pages.
//!
//! The window holds a few pages behind the current one and more ahead of it,
//! regardless of chapter boundaries. The chapter being laid out stays open
//! just past the end of the window, so reading forward never re-reads
//! anything: call [`Reader::work`] when idle to top the window up in small
//! steps. Only paging back past the window re-paginates (until layouts are
//! cached on the SD card).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::epub::{ChapterParser, EntryReader, Epub, EpubError, Source, Token};
use crate::layout::{LayoutConfig, LayoutError, Page, Paginator};
use crate::picture;
use crate::text::MonoMetrics;

/// Pages kept behind the current one.
pub const BEHIND: usize = 5;
/// Pages [`Reader::work`] keeps ready ahead of the current one.
pub const AHEAD: usize = 10;

/// Which page of a chapter to move to.
#[derive(Clone, Copy, Debug)]
enum Target {
    Page(usize),
    Last,
    /// A saved position: page `page` if it still starts at text `offset`,
    /// otherwise the last page starting at or before `offset`.
    Saved { page: usize, offset: u32 },
}

struct Held {
    chapter: usize,
    /// Page number within its chapter.
    index: usize,
    page: Page,
}

/// A chapter that is part-way through being paginated.
struct Stream<S: Source> {
    chapter: usize,
    tokens: ChapterParser<EntryReader<S>>,
    pager: Paginator<MonoMetrics>,
    emitted: usize,
}

pub struct Reader<S: Source + Clone> {
    epub: Epub<S>,
    cfg: LayoutConfig,
    window: VecDeque<Held>,
    /// Index of the current page in `window`.
    cur: usize,
    stream: Option<Stream<S>>,
    /// Chapter to open once `stream` is finished.
    next_chapter: usize,
    /// Page count of each chapter that has been paginated to its end.
    counts: Vec<Option<u16>>,
    /// Why the window cannot be extended; reported when the reader gets there.
    error: Option<LayoutError>,
    reloads: u32,
}

impl<S: Source + Clone> Reader<S> {
    /// Open at the first page that has any content.
    pub fn new(epub: Epub<S>, cfg: LayoutConfig) -> Result<Self, LayoutError> {
        let mut r = Self::empty(epub, cfg)?;
        r.start()?;
        Ok(r)
    }

    /// Open at a saved position, or at the start if it no longer exists.
    pub fn resume(
        epub: Epub<S>,
        cfg: LayoutConfig,
        chapter: usize,
        page: usize,
        offset: u32,
    ) -> Result<Self, LayoutError> {
        let mut r = Self::empty(epub, cfg)?;
        if chapter >= r.chapter_count() || !r.load(chapter, Target::Saved { page, offset })? {
            r.start()?;
        }
        Ok(r)
    }

    fn empty(epub: Epub<S>, cfg: LayoutConfig) -> Result<Self, LayoutError> {
        // Reject a bad configuration up front.
        Paginator::with_metrics(cfg, MonoMetrics)?;
        let mut counts = Vec::new();
        counts.resize(epub.spine.len(), None);
        Ok(Self {
            epub,
            cfg,
            window: VecDeque::new(),
            cur: 0,
            stream: None,
            next_chapter: 0,
            counts,
            error: None,
            reloads: 0,
        })
    }

    /// Move to the first page of the first chapter that has one.
    fn start(&mut self) -> Result<(), LayoutError> {
        for chapter in 0..self.chapter_count() {
            if self.load(chapter, Target::Page(0))? {
                return Ok(());
            }
        }
        Err(EpubError::Missing("readable text").into())
    }

    /// One small unit of pagination: open the next chapter, or feed one token
    /// to the open one. `false` at the end of the book.
    fn advance(&mut self) -> Result<bool, LayoutError> {
        let result = self.try_advance();
        if let Err(e) = result {
            self.stream = None;
            self.error = Some(e);
        }
        result
    }

    fn try_advance(&mut self) -> Result<bool, LayoutError> {
        let Some(stream) = &mut self.stream else {
            let chapter = self.next_chapter;
            if chapter >= self.chapter_count() {
                return Ok(false);
            }
            self.stream = Some(Stream {
                chapter,
                tokens: self.epub.chapter_stream(chapter)?,
                pager: Paginator::with_metrics(self.cfg, MonoMetrics)?,
                emitted: 0,
            });
            self.next_chapter += 1;
            return Ok(true);
        };

        let Stream {
            chapter,
            tokens,
            pager,
            emitted,
        } = stream;
        let window = &mut self.window;
        let mut sink = |page| {
            window.push_back(Held {
                chapter: *chapter,
                index: *emitted,
                page,
            });
            *emitted += 1;
        };
        let finished = match tokens.next_token()? {
            Some(mut token) => {
                // Size the slot from the picture itself, not the markup.
                if let Token::Image(image) = &mut token {
                    let entry = picture::is_jpeg_name(&image.path)
                        .then(|| self.epub.open_entry(&image.path).ok())
                        .flatten();
                    if let Some((w, h)) = entry.and_then(picture::jpeg_size) {
                        (image.width, image.height) = (Some(w), Some(h));
                    }
                }
                pager.push(&token, &mut sink);
                false
            }
            None => {
                pager.finish(&mut sink);
                true
            }
        };
        let count = u16::try_from(*emitted).map_err(|_| LayoutError::TooManyPages)?;
        if finished {
            self.counts[*chapter] = Some(count);
            // Frees the decompressor before the next chapter allocates one.
            self.stream = None;
        }
        Ok(true)
    }

    /// Discard the window and paginate `chapter` as far as `target`.
    /// `false` if the chapter has no pages.
    fn load(&mut self, chapter: usize, target: Target) -> Result<bool, LayoutError> {
        self.window.clear();
        self.stream = None;
        self.error = None;
        self.cur = 0;
        self.next_chapter = chapter;
        self.reloads += 1;
        self.advance()?;

        // Pages examined so far, and whether a saved page matched exactly.
        let (mut seen, mut exact) = (0, false);
        loop {
            let mut decided = false;
            while seen < self.window.len() {
                let held = &self.window[seen];
                let (index, start) = (held.index, held.page.start_offset);
                let is_target = match target {
                    Target::Page(t) => {
                        decided |= index >= t;
                        index <= t
                    }
                    Target::Last => true,
                    Target::Saved { page, offset } => {
                        let here = !exact && index == page && start == offset;
                        exact |= here;
                        decided |= exact || start > offset;
                        here || (!exact && (index == 0 || start <= offset))
                    }
                };
                if is_target {
                    self.cur = seen;
                    seen -= self.trim();
                }
                seen += 1;
            }
            // `stream` is gone once the chapter has been read to its end.
            if decided || self.stream.is_none() {
                break;
            }
            self.advance()?;
        }
        Ok(!self.window.is_empty())
    }

    /// Drop pages more than `BEHIND` behind; returns how many.
    fn trim(&mut self) -> usize {
        let excess = self.cur.saturating_sub(BEHIND);
        self.window.drain(..excess);
        self.cur -= excess;
        excess
    }

    /// Pages ready after the current one.
    pub fn ahead(&self) -> usize {
        self.window.len().saturating_sub(self.cur + 1)
    }

    /// Do one small step of filling the window. Returns `true` if there is
    /// more to do. Never changes the current page.
    pub fn work(&mut self) -> bool {
        if self.error.is_some() || self.ahead() >= AHEAD {
            return false;
        }
        // A failure is kept and reported by `forward` when reached.
        matches!(self.advance(), Ok(true)) && self.ahead() < AHEAD
    }

    /// Turn forward, skipping empty chapters. `false` at the end of the book.
    pub fn forward(&mut self) -> Result<bool, LayoutError> {
        loop {
            if self.cur + 1 < self.window.len() {
                self.cur += 1;
                self.trim();
                return Ok(true);
            }
            if let Some(e) = self.error {
                return Err(e);
            }
            if !self.advance()? {
                return Ok(false);
            }
        }
    }

    /// Turn back. `false` at the start of the book.
    pub fn back(&mut self) -> Result<bool, LayoutError> {
        if self.cur > 0 {
            self.cur -= 1;
            return Ok(true);
        }
        let Some((chapter, index)) = self.window.front().map(|h| (h.chapter, h.index)) else {
            return Ok(false);
        };
        if index > 0 {
            return self.load(chapter, Target::Page(index - 1));
        }
        for earlier in (0..chapter).rev() {
            if self.load(earlier, Target::Last)? {
                return Ok(true);
            }
        }
        // Nothing earlier has pages: come back (a no-op for chapter 0).
        if self.window.front().map(|h| h.chapter) != Some(chapter) {
            self.load(chapter, Target::Page(0))?;
        }
        Ok(false)
    }

    fn held(&self) -> Option<&Held> {
        self.window.get(self.cur)
    }

    /// `None` only after a failed turn.
    pub fn current(&self) -> Option<&Page> {
        self.held().map(|h| &h.page)
    }

    pub fn chapter(&self) -> usize {
        self.held().map_or(0, |h| h.chapter)
    }

    pub fn chapter_count(&self) -> usize {
        self.epub.spine.len()
    }

    /// Page number within the chapter, from 0.
    pub fn page(&self) -> usize {
        self.held().map_or(0, |h| h.index)
    }

    /// Pages in this chapter, once it has been paginated to the end.
    pub fn page_count(&self) -> Option<usize> {
        self.counts.get(self.chapter())?.map(usize::from)
    }

    /// The book, for reading the pictures on a page.
    pub fn epub(&mut self) -> &mut Epub<S> {
        &mut self.epub
    }

    /// `(chapter, page, text offset)` to save; `None` after a failed turn.
    pub fn position(&self) -> Option<(usize, usize, u32)> {
        let h = self.held()?;
        Some((h.chapter, h.index, h.page.start_offset))
    }

    /// Times the window was rebuilt, including on opening.
    pub fn reloads(&self) -> u32 {
        self.reloads
    }
}
