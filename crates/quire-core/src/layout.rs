//! Streaming pagination of chapter tokens for the 480x800 panel, plus a
//! compact binary format for caching pages on the SD card.
//!
//! The [`Paginator`] keeps at most one page, one line and one word in RAM and
//! hands each finished [`Page`] to a sink (which writes it to SD).
//!
//! # Cache file layout (little-endian)
//!
//! ```text
//! "QLY" | CACHE_VERSION u8 | signature u32 | page_count u16      (HEADER_LEN = 10)
//! then page_count x:  record_len u32 | page bytes
//! page bytes: start_offset u32 | n_items u16 | items
//! item: 0 Line      | x u16 | y u16 | len u16 | utf8
//!       1 BoldLine  | x u16 | y u16 | len u16 | utf8
//!       2 Image     | x u16 | y u16 | w u16 | h u16 | len u16 | utf8 path
//! ```
//!
//! `signature` hashes the layout configuration and metrics so a change of
//! font size or margins invalidates the cached layout. `start_offset` is the
//! chapter text byte offset of the page's first item (usable as reading
//! progress that survives re-pagination).

use alloc::string::String;
use alloc::vec::Vec;

use crate::cache::{CacheError, CACHE_VERSION};
use crate::epub::{ChapterParser, ByteRead, EpubError, ImageRef, Token};

pub const SCREEN_W: u16 = 480;
pub const SCREEN_H: u16 = 800;

const MAGIC: [u8; 3] = *b"QLY";
pub const HEADER_LEN: usize = 3 + 1 + 4 + 2;
const MAX_LINE_BYTES: usize = 1024;
const MAX_PATH_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    Epub(EpubError),
    /// Margins/font leave no usable text area.
    BadConfig,
    /// More than `u16::MAX` pages in one chapter.
    TooManyPages,
}

impl From<EpubError> for LayoutError {
    fn from(e: EpubError) -> Self {
        Self::Epub(e)
    }
}

// ------------------------------------------------------------------ Metrics

/// Glyph measurement. Implement over a real font once one exists; the
/// built-in [`FixedMetrics`] keeps layout host-testable and deterministic.
pub trait Metrics {
    fn advance(&self, c: char, bold: bool) -> u16;
    fn line_height(&self) -> u16;
    /// Stable identifier mixed into the cache signature.
    fn id(&self) -> u32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontSize {
    Small,
    Medium,
    Large,
}

/// Monospace-ish metrics: every glyph is `glyph_w` wide (spaces 2/3 of that,
/// CJK-range characters double), bold adds one pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedMetrics {
    pub glyph_w: u16,
    pub line_h: u16,
}

impl FixedMetrics {
    pub fn for_font(f: FontSize) -> Self {
        match f {
            FontSize::Small => Self { glyph_w: 9, line_h: 22 },
            FontSize::Medium => Self { glyph_w: 11, line_h: 28 },
            FontSize::Large => Self { glyph_w: 14, line_h: 34 },
        }
    }
}

impl Metrics for FixedMetrics {
    fn advance(&self, c: char, bold: bool) -> u16 {
        let base = if c == ' ' || c == '\u{a0}' {
            self.glyph_w * 2 / 3
        } else if c as u32 >= 0x2E80 {
            self.glyph_w * 2
        } else {
            self.glyph_w
        };
        base + bold as u16
    }
    fn line_height(&self) -> u16 {
        self.line_h
    }
    fn id(&self) -> u32 {
        (self.glyph_w as u32) << 16 | self.line_h as u32
    }
}

// ------------------------------------------------------------------- Config

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutConfig {
    pub screen_w: u16,
    pub screen_h: u16,
    pub margin_left: u16,
    pub margin_right: u16,
    pub margin_top: u16,
    pub margin_bottom: u16,
    pub font: FontSize,
    /// Vertical gap between paragraphs, pixels.
    pub paragraph_gap: u16,
    /// First-line indent of paragraphs, pixels.
    pub indent: u16,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            screen_w: SCREEN_W,
            screen_h: SCREEN_H,
            margin_left: 24,
            margin_right: 24,
            margin_top: 28,
            margin_bottom: 28,
            font: FontSize::Medium,
            paragraph_gap: 8,
            indent: 0,
        }
    }
}

impl LayoutConfig {
    pub fn content_w(&self) -> u16 {
        self.screen_w.saturating_sub(self.margin_left).saturating_sub(self.margin_right)
    }
    pub fn content_h(&self) -> u16 {
        self.screen_h.saturating_sub(self.margin_top).saturating_sub(self.margin_bottom)
    }

    fn signature(&self, metrics_id: u32) -> u32 {
        // FNV-1a over every field.
        let mut h: u32 = 0x811c_9dc5;
        let mut eat = |v: u32| {
            for b in v.to_le_bytes() {
                h ^= b as u32;
                h = h.wrapping_mul(0x0100_0193);
            }
        };
        for v in [
            self.screen_w,
            self.screen_h,
            self.margin_left,
            self.margin_right,
            self.margin_top,
            self.margin_bottom,
            self.paragraph_gap,
            self.indent,
        ] {
            eat(v as u32);
        }
        eat(self.font as u32);
        eat(metrics_id);
        h
    }
}

// --------------------------------------------------------------------- Page

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageItem {
    Line { x: u16, y: u16, bold: bool, text: String },
    /// Reserved box for an image; the renderer scales/dithers `path` into it.
    Image { x: u16, y: u16, w: u16, h: u16, path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Page {
    /// Chapter text byte offset of the first item.
    pub start_offset: u32,
    pub items: Vec<PageItem>,
}

struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], CacheError> {
        if self.0.len() < n {
            return Err(CacheError::Truncated);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, CacheError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, CacheError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, CacheError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn string(&mut self, max: usize) -> Result<String, CacheError> {
        let n = self.u16()? as usize;
        if n > max {
            return Err(CacheError::TooLong);
        }
        core::str::from_utf8(self.take(n)?).map(String::from).map_err(|_| CacheError::BadUtf8)
    }
}

fn put_str(out: &mut Vec<u8>, s: &str, max: usize) -> Result<(), CacheError> {
    if s.len() > max {
        return Err(CacheError::TooLong);
    }
    out.extend_from_slice(&(s.len() as u16).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

impl Page {
    pub fn encode(&self) -> Result<Vec<u8>, CacheError> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.start_offset.to_le_bytes());
        let n = u16::try_from(self.items.len()).map_err(|_| CacheError::TooLong)?;
        out.extend_from_slice(&n.to_le_bytes());
        for it in &self.items {
            match it {
                PageItem::Line { x, y, bold, text } => {
                    out.push(*bold as u8);
                    out.extend_from_slice(&x.to_le_bytes());
                    out.extend_from_slice(&y.to_le_bytes());
                    put_str(&mut out, text, MAX_LINE_BYTES)?;
                }
                PageItem::Image { x, y, w, h, path } => {
                    out.push(2);
                    for v in [x, y, w, h] {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                    put_str(&mut out, path, MAX_PATH_BYTES)?;
                }
            }
        }
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CacheError> {
        let mut r = Rd(bytes);
        let start_offset = r.u32()?;
        let n = r.u16()? as usize;
        // Each item is >= 7 bytes; refuse absurd counts before allocating.
        if n > r.0.len() / 7 {
            return Err(CacheError::Truncated);
        }
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            items.push(match r.u8()? {
                t @ (0 | 1) => {
                    let (x, y) = (r.u16()?, r.u16()?);
                    PageItem::Line { x, y, bold: t == 1, text: r.string(MAX_LINE_BYTES)? }
                }
                2 => {
                    let (x, y, w, h) = (r.u16()?, r.u16()?, r.u16()?, r.u16()?);
                    PageItem::Image { x, y, w, h, path: r.string(MAX_PATH_BYTES)? }
                }
                _ => return Err(CacheError::BadField),
            });
        }
        if !r.0.is_empty() {
            return Err(CacheError::TrailingBytes);
        }
        Ok(Self { start_offset, items })
    }

    /// `len u32 | page bytes`, ready to append to a layout file.
    pub fn encode_record(&self) -> Result<Vec<u8>, CacheError> {
        let body = self.encode()?;
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decode one record from the front of `bytes`; returns the page and
    /// the number of bytes consumed.
    pub fn decode_record(bytes: &[u8]) -> Result<(Self, usize), CacheError> {
        let mut r = Rd(bytes);
        let len = r.u32()? as usize;
        let page = Self::decode(r.take(len)?)?;
        Ok((page, 4 + len))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutHeader {
    pub signature: u32,
    pub page_count: u16,
}

impl LayoutHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut o = [0u8; HEADER_LEN];
        o[..3].copy_from_slice(&MAGIC);
        o[3] = CACHE_VERSION;
        o[4..8].copy_from_slice(&self.signature.to_le_bytes());
        o[8..10].copy_from_slice(&self.page_count.to_le_bytes());
        o
    }

    /// Decodes the first `HEADER_LEN` bytes; page records may follow.
    pub fn decode(bytes: &[u8]) -> Result<Self, CacheError> {
        let mut r = Rd(bytes);
        if r.take(3)? != MAGIC {
            return Err(CacheError::BadMagic);
        }
        let v = r.u8()?;
        if v != CACHE_VERSION {
            return Err(CacheError::BadVersion(v));
        }
        Ok(Self { signature: r.u32()?, page_count: r.u16()? })
    }

    /// True if this layout was produced by `p`'s configuration.
    pub fn matches<M: Metrics>(&self, p: &Paginator<M>) -> bool {
        self.signature == p.signature()
    }
}

// ---------------------------------------------------------------- Paginator

pub struct Paginator<M: Metrics> {
    cfg: LayoutConfig,
    m: M,
    page: Page,
    /// Next free y on the current page.
    y: u16,
    line: String,
    line_w: u16,
    line_offset: u32,
    line_indent: u16,
    line_bold: bool,
    word: String,
    word_w: u16,
    word_offset: u32,
    space_pending: bool,
    bold: bool,
    /// True right after a paragraph boundary (next line gets the indent).
    para_start: bool,
    /// A paragraph gap is owed before the next item.
    gap_owed: bool,
    offset: u32,
    pages: u32,
}

impl Paginator<FixedMetrics> {
    pub fn new(cfg: LayoutConfig) -> Result<Self, LayoutError> {
        Self::with_metrics(cfg, FixedMetrics::for_font(cfg.font))
    }
}

impl<M: Metrics> Paginator<M> {
    pub fn with_metrics(cfg: LayoutConfig, m: M) -> Result<Self, LayoutError> {
        let lh = m.line_height();
        if lh == 0
            || cfg.margin_left as u32 + cfg.margin_right as u32 >= cfg.screen_w as u32
            || cfg.margin_top as u32 + cfg.margin_bottom as u32 >= cfg.screen_h as u32
            || cfg.content_h() < lh
            || cfg.content_w() < m.advance('M', true).saturating_mul(4)
            || cfg.indent >= cfg.content_w() / 2
        {
            return Err(LayoutError::BadConfig);
        }
        Ok(Self {
            y: cfg.margin_top,
            cfg,
            m,
            page: Page::default(),
            line: String::new(),
            line_w: 0,
            line_offset: 0,
            line_indent: 0,
            line_bold: false,
            word: String::new(),
            word_w: 0,
            word_offset: 0,
            space_pending: false,
            bold: false,
            para_start: true,
            gap_owed: false,
            offset: 0,
            pages: 0,
        })
    }

    /// Cache signature of this configuration.
    pub fn signature(&self) -> u32 {
        self.cfg.signature(self.m.id())
    }

    /// Pages handed to the sink so far.
    pub fn pages_emitted(&self) -> u32 {
        self.pages
    }

    fn bottom(&self) -> u16 {
        self.cfg.screen_h - self.cfg.margin_bottom
    }

    fn space_w(&self) -> u16 {
        self.m.advance(' ', self.bold)
    }

    fn emit_page<F: FnMut(Page)>(&mut self, sink: &mut F) {
        if !self.page.items.is_empty() {
            self.pages += 1;
            sink(core::mem::take(&mut self.page));
        }
        self.y = self.cfg.margin_top;
        self.gap_owed = false;
    }

    /// Make room for an item of height `h`; starts a new page if needed.
    fn reserve<F: FnMut(Page)>(&mut self, h: u16, offset: u32, sink: &mut F) {
        if self.gap_owed && !self.page.items.is_empty() {
            self.y = self.y.saturating_add(self.cfg.paragraph_gap);
        }
        self.gap_owed = false;
        if self.y.saturating_add(h) > self.bottom() {
            self.emit_page(sink);
        }
        if self.page.items.is_empty() {
            self.page.start_offset = offset;
        }
    }

    fn flush_line<F: FnMut(Page)>(&mut self, sink: &mut F) {
        if self.line.is_empty() {
            return;
        }
        let lh = self.m.line_height();
        self.reserve(lh, self.line_offset, sink);
        let text = core::mem::take(&mut self.line);
        self.page.items.push(PageItem::Line {
            x: self.cfg.margin_left + self.line_indent,
            y: self.y,
            bold: self.line_bold,
            text,
        });
        self.y += lh;
        self.line_w = 0;
    }

    fn start_line(&mut self, offset: u32) {
        self.line_offset = offset;
        self.line_bold = self.bold;
        self.line_indent = if self.para_start { self.cfg.indent } else { 0 };
        self.para_start = false;
    }

    /// Indent applying to the line currently being built (or about to start).
    fn cur_indent(&self) -> u16 {
        if !self.line.is_empty() {
            self.line_indent
        } else if self.para_start {
            self.cfg.indent
        } else {
            0
        }
    }

    fn push_glyphs<F: FnMut(Page)>(&mut self, word: &str, offset: u32, sink: &mut F) {
        let w: u16 =
            word.chars().map(|c| self.m.advance(c, self.bold)).fold(0, u16::saturating_add);
        if !self.line.is_empty() {
            let sp = self.space_w();
            if self.line_w.saturating_add(sp).saturating_add(w)
                <= self.cfg.content_w() - self.cur_indent()
            {
                self.line.push(' ');
                self.line.push_str(word);
                self.line_w += sp + w;
                return;
            }
            self.flush_line(sink);
        }
        if w <= self.cfg.content_w() - self.cur_indent() {
            self.start_line(offset);
            self.line.push_str(word);
            self.line_w = w;
            return;
        }
        // Overlong word: split by character.
        let mut off = offset;
        for c in word.chars() {
            let cw = self.m.advance(c, self.bold);
            if !self.line.is_empty() && self.line_w + cw > self.cfg.content_w() - self.cur_indent() {
                self.flush_line(sink);
            }
            if self.line.is_empty() {
                self.start_line(off);
            }
            self.line.push(c);
            self.line_w += cw;
            off += c.len_utf8() as u32;
        }
    }

    fn flush_word<F: FnMut(Page)>(&mut self, sink: &mut F) {
        if self.word.is_empty() {
            return;
        }
        let word = core::mem::take(&mut self.word);
        let off = self.word_offset;
        self.word_w = 0;
        self.push_glyphs(&word, off, sink);
    }

    fn end_paragraph<F: FnMut(Page)>(&mut self, sink: &mut F) {
        self.flush_word(sink);
        self.flush_line(sink);
        self.space_pending = false;
        if !self.para_start {
            self.gap_owed = true;
        }
        self.para_start = true;
    }

    fn text<F: FnMut(Page)>(&mut self, t: &str, sink: &mut F) {
        for c in t.chars() {
            if c.is_whitespace() && c != '\u{a0}' {
                self.flush_word(sink);
                self.space_pending = true;
            } else {
                if self.word.is_empty() {
                    self.word_offset = self.offset;
                }
                self.word_w = self.word_w.saturating_add(self.m.advance(c, self.bold));
                self.word.push(c);
            }
            self.offset = self.offset.saturating_add(c.len_utf8() as u32);
        }
    }

    /// Image slot size: honours width/height attributes (scaled down to fit,
    /// aspect preserved), otherwise full width by half the content height.
    fn image_slot(&self, img: &ImageRef) -> (u16, u16) {
        let (cw, ch) = (self.cfg.content_w() as u32, self.cfg.content_h() as u32);
        // Pictures may use the margins: shrinking one by a few percent to fit
        // them blurs fine lines.
        let (full_w, full_h) = (self.cfg.screen_w as u32, self.cfg.screen_h as u32);
        match (img.width, img.height) {
            (Some(w), Some(h)) => {
                let (w, h) = (w as u32, h as u32);
                // Scale factor = min(1, cw/w, ch/h) in integer math.
                let (mut sw, mut sh) = (w, h);
                if sw > full_w {
                    sh = sh * full_w / sw;
                    sw = full_w;
                }
                if sh > full_h {
                    sw = sw * full_h / sh;
                    sh = full_h;
                }
                (sw.max(1) as u16, sh.max(1) as u16)
            }
            _ => (cw as u16, (ch / 2) as u16),
        }
    }

    fn image<F: FnMut(Page)>(&mut self, img: &ImageRef, sink: &mut F) {
        self.end_paragraph(sink);
        let (w, h) = self.image_slot(img);
        let tall = h > self.cfg.content_h();
        if tall {
            // Taller than the text area: a page to itself, centred on screen.
            self.emit_page(sink);
            self.y = (self.cfg.screen_h - h) / 2;
            self.page.start_offset = self.offset;
        } else {
            self.reserve(h, self.offset, sink);
        }
        let x = if w > self.cfg.content_w() {
            (self.cfg.screen_w - w) / 2
        } else {
            self.cfg.margin_left + (self.cfg.content_w() - w) / 2
        };
        self.page.items.push(PageItem::Image { x, y: self.y, w, h, path: img.path.clone() });
        if tall {
            self.emit_page(sink);
        } else {
            self.y += h;
            self.gap_owed = true;
        }
    }

    /// Feed one token; completed pages are passed to `sink`.
    pub fn push<F: FnMut(Page)>(&mut self, tok: &Token, sink: &mut F) {
        match tok {
            Token::Text(t) => self.text(t, sink),
            Token::Para => self.end_paragraph(sink),
            Token::LineBreak => {
                self.flush_word(sink);
                self.flush_line(sink);
                self.space_pending = false;
            }
            Token::Heading(on) => {
                self.flush_word(sink);
                self.bold = *on;
            }
            Token::Image(i) => self.image(i, sink),
        }
    }

    /// Flush trailing content and the last page.
    pub fn finish<F: FnMut(Page)>(&mut self, sink: &mut F) {
        self.end_paragraph(sink);
        self.emit_page(sink);
    }

    /// Paginate a whole chapter, streaming pages to `sink`. Returns the page
    /// count. Resets the paginator state for reuse on the next chapter.
    pub fn paginate<R: ByteRead, F: FnMut(Page)>(
        &mut self,
        chapter: &mut ChapterParser<R>,
        sink: &mut F,
    ) -> Result<u16, LayoutError> {
        let mut result = Ok(());
        while let Some(tok) = chapter.next_token()? {
            self.push(&tok, sink);
            if self.pages > u16::MAX as u32 {
                result = Err(LayoutError::TooManyPages);
                break;
            }
        }
        self.finish(sink);
        let n = self.pages;
        self.reset();
        result?;
        u16::try_from(n).map_err(|_| LayoutError::TooManyPages)
    }

    fn reset(&mut self) {
        self.page = Page::default();
        self.y = self.cfg.margin_top;
        self.line.clear();
        self.line_w = 0;
        self.word.clear();
        self.word_w = 0;
        self.space_pending = false;
        self.bold = false;
        self.para_start = true;
        self.gap_owed = false;
        self.offset = 0;
        self.pages = 0;
    }
}

// -------------------------------------------------------------------- Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epub::fixture::*;
    use crate::epub::{Epub, SliceSource};

    fn text(s: &str) -> Token {
        Token::Text(s.into())
    }

    fn run(cfg: LayoutConfig, toks: &[Token]) -> Vec<Page> {
        let mut p = Paginator::new(cfg).unwrap();
        let mut pages = Vec::new();
        let mut sink = |pg: Page| pages.push(pg);
        for t in toks {
            p.push(t, &mut sink);
        }
        p.finish(&mut sink);
        pages
    }

    fn lines(p: &Page) -> Vec<&str> {
        p.items
            .iter()
            .filter_map(|i| if let PageItem::Line { text, .. } = i { Some(text.as_str()) } else { None })
            .collect()
    }

    fn check_bounds(cfg: &LayoutConfig, pages: &[Page]) {
        let m = FixedMetrics::for_font(cfg.font);
        for p in pages {
            assert!(!p.items.is_empty());
            let mut last_bottom = 0;
            for it in &p.items {
                let (x, y, w, h) = match it {
                    PageItem::Line { x, y, bold, text } => {
                        let w: u16 = text.chars().map(|c| m.advance(c, *bold)).sum();
                        (*x, *y, w, m.line_height())
                    }
                    PageItem::Image { x, y, w, h, .. } => (*x, *y, *w, *h),
                };
                assert!(x >= cfg.margin_left && x + w <= cfg.screen_w - cfg.margin_right, "x {x} w {w}");
                assert!(y >= cfg.margin_top && y + h <= cfg.screen_h - cfg.margin_bottom, "y {y} h {h}");
                assert!(y >= last_bottom, "overlap");
                last_bottom = y + h;
            }
        }
    }

    #[test]
    fn config_validation() {
        let mut c = LayoutConfig::default();
        assert!(Paginator::new(c).is_ok());
        c.margin_left = 400;
        c.margin_right = 80;
        assert_eq!(Paginator::new(c).err(), Some(LayoutError::BadConfig));
        let mut c = LayoutConfig::default();
        c.margin_top = 400;
        c.margin_bottom = 390;
        assert_eq!(Paginator::new(c).err(), Some(LayoutError::BadConfig));
        let mut c = LayoutConfig::default();
        c.indent = 300;
        assert_eq!(Paginator::new(c).err(), Some(LayoutError::BadConfig));
    }

    #[test]
    fn wraps_words_and_collapses_whitespace() {
        let cfg = LayoutConfig::default();
        let pages = run(cfg, &[text("  hello \n\t world  "), Token::Para]);
        assert_eq!(lines(&pages[0]), ["hello world"]);

        // 432px content / 11px glyph = 39 columns; 20 five-letter words wrap.
        let words = "alpha ".repeat(20);
        let pages = run(cfg, &[text(&words)]);
        let ls = lines(&pages[0]);
        assert!(ls.len() >= 3);
        assert!(ls.iter().all(|l| !l.starts_with(' ') && !l.ends_with(' ')));
        assert_eq!(ls.join(" "), words.trim());
        check_bounds(&cfg, &pages);
    }

    #[test]
    fn words_split_across_text_tokens_stay_joined() {
        let pages = run(LayoutConfig::default(), &[text("foo"), text("bar baz"), text("qux")]);
        assert_eq!(lines(&pages[0]), ["foobar bazqux"]);
    }

    #[test]
    fn overlong_word_is_hard_broken() {
        let cfg = LayoutConfig::default();
        let long = "x".repeat(100);
        let pages = run(cfg, &[text(&long)]);
        let ls = lines(&pages[0]);
        assert!(ls.len() >= 3);
        assert_eq!(ls.concat(), long);
        check_bounds(&cfg, &pages);
    }

    #[test]
    fn paragraph_gap_indent_and_line_breaks() {
        let mut cfg = LayoutConfig::default();
        cfg.indent = 20;
        let pages = run(
            cfg,
            &[Token::Para, text("one"), Token::LineBreak, text("two"), Token::Para, Token::Para, text("three"), Token::Para],
        );
        let ys: Vec<(u16, u16)> = pages[0]
            .items
            .iter()
            .map(|i| match i {
                PageItem::Line { x, y, .. } => (*x, *y),
                _ => unreachable!(),
            })
            .collect();
        let lh = FixedMetrics::for_font(cfg.font).line_h;
        assert_eq!(ys[0], (cfg.margin_left + 20, cfg.margin_top));
        assert_eq!(ys[1].1, cfg.margin_top + lh); // <br/>: no gap
        assert_eq!(ys[1].0, cfg.margin_left); // not a new paragraph: no indent
        // One gap despite two Para tokens; paragraph starts indented again.
        assert_eq!(ys[2], (cfg.margin_left + 20, cfg.margin_top + 2 * lh + cfg.paragraph_gap));
    }

    #[test]
    fn heading_is_bold() {
        let pages = run(
            LayoutConfig::default(),
            &[Token::Heading(true), text("Title"), Token::Heading(false), Token::Para, text("body")],
        );
        let bolds: Vec<bool> = pages[0]
            .items
            .iter()
            .map(|i| matches!(i, PageItem::Line { bold: true, .. }))
            .collect();
        assert_eq!(bolds, [true, false]);
    }

    #[test]
    fn paginates_long_text_with_monotonic_offsets() {
        let cfg = LayoutConfig::default();
        let mut toks = Vec::new();
        for i in 0..200 {
            toks.push(Token::Para);
            toks.push(text(&alloc::format!("Paragraph {i} with a handful of words in it to wrap around.")));
        }
        let pages = run(cfg, &toks);
        assert!(pages.len() > 3);
        check_bounds(&cfg, &pages);
        assert_eq!(pages[0].start_offset, 0);
        assert!(pages.windows(2).all(|w| w[0].start_offset < w[1].start_offset));
        // Every word survives exactly once.
        let all: String = pages.iter().flat_map(lines).collect::<Vec<_>>().join(" ");
        assert_eq!(all.matches("Paragraph").count(), 200);
    }

    #[test]
    fn font_size_changes_page_count_and_signature() {
        let mut toks = Vec::new();
        for i in 0..150 {
            toks.push(Token::Para);
            toks.push(text(&alloc::format!("Line {i} lorem ipsum dolor sit amet consectetur.")));
        }
        let mut small = LayoutConfig::default();
        small.font = FontSize::Small;
        let mut large = LayoutConfig::default();
        large.font = FontSize::Large;
        assert!(run(small, &toks).len() < run(large, &toks).len());
        assert_ne!(
            Paginator::new(small).unwrap().signature(),
            Paginator::new(large).unwrap().signature()
        );
        let mut wide = LayoutConfig::default();
        wide.margin_left = 40;
        assert_ne!(
            Paginator::new(wide).unwrap().signature(),
            Paginator::new(LayoutConfig::default()).unwrap().signature()
        );
    }

    #[test]
    fn image_slots() {
        let cfg = LayoutConfig::default();
        let img = |w, h| {
            Token::Image(ImageRef { path: "a/b.png".into(), alt: String::new(), width: w, height: h })
        };
        // Attributes smaller than the page are kept; centred horizontally.
        let pages = run(cfg, &[text("before"), img(Some(200), Some(100)), text("after")]);
        assert_eq!(pages.len(), 1);
        match &pages[0].items[1] {
            PageItem::Image { x, y, w, h, path } => {
                assert_eq!((*w, *h), (200, 100));
                assert_eq!(*x, 24 + (432 - 200) / 2);
                assert_eq!(*y, 28 + 28 + cfg.paragraph_gap);
                assert_eq!(path, "a/b.png");
            }
            o => panic!("{o:?}"),
        }
        let PageItem::Line { y: after_y, .. } = pages[0].items[2] else { panic!() };
        assert_eq!(after_y, 28 + 28 + 8 + 100 + 8);

        // Oversized attrs scale down preserving aspect; no attrs -> default slot.
        let pages = run(cfg, &[img(Some(864), Some(1600))]);
        let PageItem::Image { w, h, .. } = pages[0].items[0] else { panic!() };
        assert!(w <= 480 && h <= 800);
        assert!((w as i32 * 1600 - h as i32 * 864).abs() < 1600 * 2);
        let pages = run(cfg, &[img(None, None)]);
        let PageItem::Image { w, h, .. } = pages[0].items[0] else { panic!() };
        assert_eq!((w, h), (432, 372));
        check_bounds(&cfg, &pages);
    }

    #[test]
    fn page_sized_pictures_keep_their_size_and_get_a_page() {
        let cfg = LayoutConfig::default();
        let img = |w, h| {
            let path = "p.jpg".into();
            Token::Image(ImageRef { path, alt: String::new(), width: Some(w), height: Some(h) })
        };
        let pages = run(cfg, &[text("a"), img(480, 800), img(480, 760), text("b")]);
        assert_eq!(pages.len(), 4);
        for (page, (h, y)) in pages[1..3].iter().zip([(800, 0), (760, 20)]) {
            let [PageItem::Image { x, y: top, w, h: height, .. }] = &page.items[..] else {
                panic!("{page:?}");
            };
            assert_eq!((*x, *top, *w, *height), (0, y, 480, h));
        }
        assert!(matches!(pages[3].items[0], PageItem::Line { y: 28, .. }));

        // Wider than the text but short: stays in the flow, using the margins.
        let pages = run(cfg, &[text("a"), img(480, 257), text("b")]);
        assert_eq!(pages.len(), 1);
        assert!(matches!(pages[0].items[1], PageItem::Image { x: 0, w: 480, h: 257, .. }));
    }

    #[test]
    fn image_that_does_not_fit_moves_to_next_page() {
        let cfg = LayoutConfig::default();
        let mut toks = Vec::new();
        // Fill most of page one with text, then a half-page image.
        for i in 0..15 {
            toks.push(Token::Para);
            toks.push(text(&alloc::format!("filler {i}")));
        }
        toks.push(Token::Image(ImageRef { path: "i.png".into(), alt: String::new(), width: None, height: None }));
        toks.push(text("tail"));
        let pages = run(cfg, &toks);
        assert_eq!(pages.len(), 2);
        assert!(matches!(pages[1].items[0], PageItem::Image { y, .. } if y == cfg.margin_top));
        check_bounds(&cfg, &pages);
    }

    #[test]
    fn empty_input_yields_no_pages() {
        assert!(run(LayoutConfig::default(), &[Token::Para, text("   "), Token::Para]).is_empty());
    }

    #[test]
    fn serialization_round_trip() {
        let page = Page {
            start_offset: 12345,
            items: alloc::vec![
                PageItem::Line { x: 24, y: 28, bold: true, text: "Héllo 書".into() },
                PageItem::Line { x: 24, y: 56, bold: false, text: String::new() },
                PageItem::Image { x: 1, y: 2, w: 3, h: 4, path: "OEBPS/i.png".into() },
            ],
        };
        let enc = page.encode().unwrap();
        assert_eq!(Page::decode(&enc).unwrap(), page);
        let rec = page.encode_record().unwrap();
        assert_eq!(Page::decode_record(&rec).unwrap(), (page.clone(), rec.len()));

        let h = LayoutHeader { signature: 0xDEAD_BEEF, page_count: 7 };
        assert_eq!(LayoutHeader::decode(&h.encode()).unwrap(), h);
        assert_eq!(Page::decode(&Page::default().encode().unwrap()).unwrap(), Page::default());
    }

    #[test]
    fn serialization_rejects_corruption() {
        let page = Page {
            start_offset: 1,
            items: alloc::vec![
                PageItem::Line { x: 1, y: 2, bold: false, text: "abc".into() },
                PageItem::Image { x: 1, y: 2, w: 3, h: 4, path: "p".into() },
            ],
        };
        let good = page.encode().unwrap();
        for n in 0..good.len() {
            assert!(Page::decode(&good[..n]).is_err(), "prefix {n}");
        }
        let mut v = good.clone();
        v.push(0);
        assert_eq!(Page::decode(&v), Err(CacheError::TrailingBytes));
        let mut v = good.clone();
        v[6] = 9; // item tag
        assert_eq!(Page::decode(&v), Err(CacheError::BadField));
        let mut v = good.clone();
        v[4] = 0xFF; // absurd item count
        v[5] = 0xFF;
        assert_eq!(Page::decode(&v), Err(CacheError::Truncated));
        let mut v = good.clone();
        *v.iter_mut().find(|b| **b == b'a').unwrap() = 0xFF;
        assert_eq!(Page::decode(&v), Err(CacheError::BadUtf8));

        let mut big = page.clone();
        big.items[0] = PageItem::Line { x: 0, y: 0, bold: false, text: "x".repeat(MAX_LINE_BYTES + 1) };
        assert_eq!(big.encode(), Err(CacheError::TooLong));

        let h = LayoutHeader { signature: 1, page_count: 1 }.encode();
        assert_eq!(LayoutHeader::decode(&h[..5]), Err(CacheError::Truncated));
        let mut v = h;
        v[0] = b'X';
        assert_eq!(LayoutHeader::decode(&v), Err(CacheError::BadMagic));
        let mut v = h;
        v[3] = CACHE_VERSION + 1;
        assert_eq!(LayoutHeader::decode(&v), Err(CacheError::BadVersion(CACHE_VERSION + 1)));
    }

    #[test]
    fn end_to_end_epub_chapter_to_cache_file() {
        let bytes = epub_bytes();
        let mut epub = Epub::open(SliceSource(&bytes)).unwrap();
        let mut pag = Paginator::new(LayoutConfig::default()).unwrap();

        // Chapter 0 is the 4000-paragraph deflated one; write like the SD path:
        // header placeholder, streamed records, patched page count.
        let mut file = alloc::vec![0u8; HEADER_LEN];
        let mut err = None;
        let n = {
            let mut ch = epub.chapter(0).unwrap();
            pag.paginate(&mut ch, &mut |p: Page| match p.encode_record() {
                Ok(r) => file.extend_from_slice(&r),
                Err(e) => err = Some(e),
            })
            .unwrap()
        };
        assert!(err.is_none());
        assert!(n > 100);
        file[..HEADER_LEN]
            .copy_from_slice(&LayoutHeader { signature: pag.signature(), page_count: n }.encode());

        // Read back.
        let h = LayoutHeader::decode(&file).unwrap();
        assert!(h.matches(&pag));
        assert_eq!(h.page_count, n);
        let mut rest = &file[HEADER_LEN..];
        let mut count = 0;
        let mut seen = 0;
        while !rest.is_empty() {
            let (p, used) = Page::decode_record(rest).unwrap();
            seen += lines(&p).iter().filter(|l| l.contains("Paragraph number")).count();
            rest = &rest[used..];
            count += 1;
        }
        assert_eq!(count, n);
        assert_eq!(seen, 4000);

        // Paginator is reusable: chapter 1 has an image slot.
        let mut pages = Vec::new();
        let mut ch = epub.chapter(1).unwrap();
        let n1 = pag.paginate(&mut ch, &mut |p| pages.push(p)).unwrap();
        assert_eq!(n1 as usize, pages.len());
        let imgs: Vec<_> = pages
            .iter()
            .flat_map(|p| p.items.iter())
            .filter_map(|i| if let PageItem::Image { path, w, h, .. } = i { Some((path.clone(), *w, *h)) } else { None })
            .collect();
        assert_eq!(imgs, [("OEBPS/images/pic.png".into(), 200, 100)]);
        let all: Vec<&str> = pages.iter().flat_map(lines).collect();
        assert!(all.iter().any(|l| l.contains("Chapter")));
        assert!(!all.iter().any(|l| l.contains("Skip me")));
        check_bounds(&LayoutConfig::default(), &pages);
    }
}
