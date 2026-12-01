//! Page-by-page reading with bounded memory.
//!
//! Only a few pages around the current one are held. Turning past them
//! re-paginates the chapter from the EPUB (until layouts are cached on SD).

use alloc::collections::VecDeque;

use crate::epub::{Epub, EpubError, Source};
use crate::layout::{LayoutConfig, LayoutError, Page, Paginator};
use crate::text::MonoMetrics;

/// Pages kept before and after the one asked for.
const BEHIND: usize = 4;
const AHEAD: usize = 8;

/// A run of consecutive pages collected while a chapter is paginated.
#[derive(Default)]
struct Window {
    first: usize,
    pages: VecDeque<Page>,
}

impl Window {
    /// Offer page `index` (in order from 0). `target` is `None` for "last".
    fn offer(&mut self, index: usize, page: Page, target: Option<usize>) {
        match target {
            Some(t) if index > t => {
                if index <= t + AHEAD {
                    self.pages.push_back(page);
                }
            }
            _ => {
                self.pages.push_back(page);
                if self.pages.len() > BEHIND + 1 {
                    self.pages.pop_front();
                }
                self.first = index + 1 - self.pages.len();
            }
        }
    }

    fn get(&self, index: usize) -> Option<&Page> {
        self.pages.get(index.checked_sub(self.first)?)
    }

    fn clear(&mut self) {
        self.first = 0;
        self.pages.clear();
    }
}

pub struct Reader<S: Source> {
    epub: Epub<S>,
    pager: Paginator<MonoMetrics>,
    window: Window,
    chapter: usize,
    page: usize,
    page_count: usize,
}

impl<S: Source> Reader<S> {
    /// Open at the first page that has any content.
    pub fn new(epub: Epub<S>, cfg: LayoutConfig) -> Result<Self, LayoutError> {
        let mut r = Self {
            epub,
            pager: Paginator::with_metrics(cfg, MonoMetrics)?,
            window: Window::default(),
            chapter: 0,
            page: 0,
            page_count: 0,
        };
        for chapter in 0..r.chapter_count() {
            if r.load(chapter, Some(0))? {
                return Ok(r);
            }
        }
        Err(EpubError::Missing("readable text").into())
    }

    /// Paginate `chapter` and move to `target` (`None` = its last page).
    /// `false` if the chapter is empty; the position is then unchanged but
    /// no page is held.
    fn load(&mut self, chapter: usize, target: Option<usize>) -> Result<bool, LayoutError> {
        // Free the old pages before allocating the decompressor.
        self.window.clear();
        let window = &mut self.window;
        let mut index = 0;
        let mut tokens = self.epub.chapter(chapter)?;
        let count = self.pager.paginate(&mut tokens, &mut |p| {
            window.offer(index, p, target);
            index += 1;
        })? as usize;
        if count == 0 {
            return Ok(false);
        }
        self.chapter = chapter;
        self.page_count = count;
        self.page = target.unwrap_or(count - 1).min(count - 1);
        Ok(true)
    }

    fn show(&mut self, page: usize) -> Result<(), LayoutError> {
        if self.window.get(page).is_some() {
            self.page = page;
        } else {
            self.load(self.chapter, Some(page))?;
        }
        Ok(())
    }

    /// Turn forward, skipping empty chapters. `false` at the end of the book.
    pub fn forward(&mut self) -> Result<bool, LayoutError> {
        if self.page + 1 < self.page_count {
            self.show(self.page + 1)?;
            return Ok(true);
        }
        for chapter in self.chapter + 1..self.chapter_count() {
            if self.load(chapter, Some(0))? {
                return Ok(true);
            }
        }
        self.restore()?;
        Ok(false)
    }

    /// Turn back. `false` at the start of the book.
    pub fn back(&mut self) -> Result<bool, LayoutError> {
        if self.page > 0 {
            self.show(self.page - 1)?;
            return Ok(true);
        }
        for chapter in (0..self.chapter).rev() {
            if self.load(chapter, None)? {
                return Ok(true);
            }
        }
        self.restore()?;
        Ok(false)
    }

    /// Reload the current page if a search for another chapter dropped it.
    fn restore(&mut self) -> Result<(), LayoutError> {
        if self.window.get(self.page).is_none() {
            self.load(self.chapter, Some(self.page))?;
        }
        Ok(())
    }

    /// `None` only after a failed turn.
    pub fn current(&self) -> Option<&Page> {
        self.window.get(self.page)
    }

    pub fn chapter(&self) -> usize {
        self.chapter
    }

    pub fn chapter_count(&self) -> usize {
        self.epub.spine.len()
    }

    pub fn page(&self) -> usize {
        self.page
    }

    pub fn page_count(&self) -> usize {
        self.page_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(total: usize, target: Option<usize>) -> Window {
        let mut w = Window::default();
        for i in 0..total {
            let page = Page {
                start_offset: i as u32,
                ..Page::default()
            };
            w.offer(i, page, target);
        }
        w
    }

    fn held(w: &Window) -> (u32, u32) {
        (
            w.pages.front().unwrap().start_offset,
            w.pages.back().unwrap().start_offset,
        )
    }

    #[test]
    fn window_surrounds_the_target_and_stays_bounded() {
        for (target, range) in [(Some(0), (0, 8)), (Some(50), (46, 58)), (None, (95, 99))] {
            let w = collect(100, target);
            assert_eq!(held(&w), range, "{target:?}");
            assert_eq!(w.first as u32, range.0);
            assert_eq!(w.get(range.0 as usize).unwrap().start_offset, range.0);
            assert!(w.pages.len() <= BEHIND + 1 + AHEAD);
        }
        assert!(collect(100, Some(50)).get(45).is_none());
        assert!(collect(100, Some(50)).get(59).is_none());
    }
}
