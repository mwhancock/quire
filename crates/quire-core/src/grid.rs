//! Cover grid pagination and the 1-bit fallback cover generator.

use crate::cache::{CoverThumb, COVER_H, COVER_W};
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

// ---------------------------------------------------------------- Pagination

pub const SCREEN_W: usize = 480;
pub const SCREEN_H: usize = 800;
pub const COLS: usize = 3;
pub const ROWS: usize = 3;
pub const PER_PAGE: usize = COLS * ROWS;
const GAP_X: usize = (SCREEN_W - COLS * COVER_W) / (COLS + 1);
const TOP: usize = 24;
const GAP_Y: usize = 24;

/// Number of pages for `total` books. An empty library still has one (empty) page.
pub fn page_count(total: usize) -> usize {
    total.div_ceil(PER_PAGE).max(1)
}

/// Clamp a page number into `0..page_count(total)`.
pub fn clamp_page(total: usize, page: usize) -> usize {
    page.min(page_count(total) - 1)
}

/// Book indices shown on `page` (clamped). Empty for an empty library.
pub fn page_range(total: usize, page: usize) -> Range<usize> {
    let start = (clamp_page(total, page) * PER_PAGE).min(total);
    start..(start + PER_PAGE).min(total)
}

/// Top-left pixel of the thumbnail in grid slot `slot` (`0..PER_PAGE`).
pub fn slot_origin(slot: usize) -> (usize, usize) {
    let (col, row) = (slot % COLS, (slot / COLS) % ROWS);
    (GAP_X + col * (COVER_W + GAP_X), TOP + row * (COVER_H + GAP_Y))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

/// Move the selected book index. Movement clamps at the edges, and moving
/// down from a short last row lands on the final book. `total == 0` yields 0.
pub fn move_selection(sel: usize, total: usize, dir: Dir) -> usize {
    if total == 0 {
        return 0;
    }
    let sel = sel.min(total - 1);
    match dir {
        Dir::Left => sel.saturating_sub(1),
        Dir::Right => (sel + 1).min(total - 1),
        Dir::Up => sel.saturating_sub(COLS),
        Dir::Down => {
            if sel + COLS < total {
                sel + COLS
            } else if sel / COLS < (total - 1) / COLS {
                total - 1
            } else {
                sel
            }
        }
    }
}

/// Page containing book index `sel`.
pub fn page_of(sel: usize) -> usize {
    sel / PER_PAGE
}

// ------------------------------------------------------------ Fallback cover

const BORDER_OUTER: usize = 0;
const BORDER_INNER: usize = 3;
const TEXT_X0: usize = 8;
const TEXT_COLS: usize = (COVER_W - 2 * TEXT_X0) / 8; // 15
const LINE_H: usize = 12;
const TITLE_TOP: usize = 20;
const TITLE_MAX_LINES: usize = 10;
const RULE_Y: usize = 148;
const AUTHOR_TOP: usize = 158;
const AUTHOR_MAX_LINES: usize = 3;

/// Render a bordered title/author cover. Deterministic for the same inputs.
pub fn fallback_cover(title: &str, author: &str) -> CoverThumb {
    let mut c = CoverThumb::blank();
    draw_rect(&mut c, BORDER_OUTER);
    draw_rect(&mut c, BORDER_INNER);

    let title_lines = wrap(title, TEXT_COLS, TITLE_MAX_LINES);
    for (i, l) in title_lines.iter().enumerate() {
        draw_centered(&mut c, l, TITLE_TOP + i * LINE_H);
    }
    if !author.trim().is_empty() {
        for x in 24..COVER_W - 24 {
            c.set(x, RULE_Y, true);
        }
        for (i, l) in wrap(author, TEXT_COLS, AUTHOR_MAX_LINES).iter().enumerate() {
            draw_centered(&mut c, l, AUTHOR_TOP + i * LINE_H);
        }
    }
    c
}

fn draw_rect(c: &mut CoverThumb, inset: usize) {
    let (x1, y1) = (COVER_W - 1 - inset, COVER_H - 1 - inset);
    for x in inset..=x1 {
        c.set(x, inset, true);
        c.set(x, y1, true);
    }
    for y in inset..=y1 {
        c.set(inset, y, true);
        c.set(x1, y, true);
    }
}

fn draw_centered(c: &mut CoverThumb, line: &str, y: usize) {
    let n = line.chars().count();
    let x0 = (COVER_W - n * 8) / 2;
    for (i, ch) in line.chars().enumerate() {
        draw_glyph(c, ch, x0 + i * 8, y);
    }
}

fn draw_glyph(c: &mut CoverThumb, ch: char, x0: usize, y0: usize) {
    let g = glyph(ch);
    for (row, bits) in g.iter().enumerate() {
        for col in 0..8 {
            if bits & (1 << col) != 0 {
                c.set(x0 + col, y0 + row, true);
            }
        }
    }
}

/// Printable ASCII maps to its glyph; everything else becomes `?`.
fn glyph(ch: char) -> &'static [u8; 8] {
    let code = ch as u32;
    let idx = if (0x20..=0x7E).contains(&code) { code - 0x20 } else { b'?' as u32 - 0x20 };
    &FONT[idx as usize]
}

fn sanitize(ch: char) -> char {
    if (' '..='~').contains(&ch) { ch } else if ch.is_whitespace() { ' ' } else { '?' }
}

/// Greedy word wrap into at most `max_lines` lines of `cols` chars. If text
/// is cut off, the last line ends in "...".
fn wrap(text: &str, cols: usize, max_lines: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    let mut truncated = false;

    'words: for word in text.split_whitespace() {
        let mut chars: Vec<char> = word.chars().map(sanitize).collect();
        loop {
            let wl = chars.len();
            let needed = if cur_len == 0 { wl } else { cur_len + 1 + wl };
            if needed <= cols {
                if cur_len > 0 {
                    cur.push(' ');
                    cur_len += 1;
                }
                cur.extend(chars.iter());
                cur_len += wl;
                continue 'words;
            }
            // Doesn't fit: flush current line if non-empty, else hard-split the word.
            if cur_len > 0 {
                lines.push(core::mem::take(&mut cur));
                cur_len = 0;
            } else {
                lines.push(chars.drain(..cols).collect());
            }
            if lines.len() == max_lines {
                truncated = true;
                break 'words;
            }
        }
    }
    if !truncated && cur_len > 0 {
        if lines.len() == max_lines {
            truncated = true;
        } else {
            lines.push(cur);
        }
    }
    if truncated {
        if let Some(last) = lines.last_mut() {
            let keep: String = last.chars().take(cols.saturating_sub(3)).collect();
            *last = keep.trim_end().into();
            last.push_str("...");
        }
    }
    lines
}

/// Public-domain font8x8_basic, U+0020..=U+007E. Bit 0 = leftmost pixel.
#[rustfmt::skip]
static FONT: [[u8; 8]; 95] = [
    [0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00], [0x18,0x3C,0x3C,0x18,0x18,0x00,0x18,0x00],
    [0x36,0x36,0x00,0x00,0x00,0x00,0x00,0x00], [0x36,0x36,0x7F,0x36,0x7F,0x36,0x36,0x00],
    [0x0C,0x3E,0x03,0x1E,0x30,0x1F,0x0C,0x00], [0x00,0x63,0x33,0x18,0x0C,0x66,0x63,0x00],
    [0x1C,0x36,0x1C,0x6E,0x3B,0x33,0x6E,0x00], [0x06,0x06,0x03,0x00,0x00,0x00,0x00,0x00],
    [0x18,0x0C,0x06,0x06,0x06,0x0C,0x18,0x00], [0x06,0x0C,0x18,0x18,0x18,0x0C,0x06,0x00],
    [0x00,0x66,0x3C,0xFF,0x3C,0x66,0x00,0x00], [0x00,0x0C,0x0C,0x3F,0x0C,0x0C,0x00,0x00],
    [0x00,0x00,0x00,0x00,0x00,0x0C,0x0C,0x06], [0x00,0x00,0x00,0x3F,0x00,0x00,0x00,0x00],
    [0x00,0x00,0x00,0x00,0x00,0x0C,0x0C,0x00], [0x60,0x30,0x18,0x0C,0x06,0x03,0x01,0x00],
    [0x3E,0x63,0x73,0x7B,0x6F,0x67,0x3E,0x00], [0x0C,0x0E,0x0C,0x0C,0x0C,0x0C,0x3F,0x00],
    [0x1E,0x33,0x30,0x1C,0x06,0x33,0x3F,0x00], [0x1E,0x33,0x30,0x1C,0x30,0x33,0x1E,0x00],
    [0x38,0x3C,0x36,0x33,0x7F,0x30,0x78,0x00], [0x3F,0x03,0x1F,0x30,0x30,0x33,0x1E,0x00],
    [0x1C,0x06,0x03,0x1F,0x33,0x33,0x1E,0x00], [0x3F,0x33,0x30,0x18,0x0C,0x0C,0x0C,0x00],
    [0x1E,0x33,0x33,0x1E,0x33,0x33,0x1E,0x00], [0x1E,0x33,0x33,0x3E,0x30,0x18,0x0E,0x00],
    [0x00,0x0C,0x0C,0x00,0x00,0x0C,0x0C,0x00], [0x00,0x0C,0x0C,0x00,0x00,0x0C,0x0C,0x06],
    [0x18,0x0C,0x06,0x03,0x06,0x0C,0x18,0x00], [0x00,0x00,0x3F,0x00,0x00,0x3F,0x00,0x00],
    [0x06,0x0C,0x18,0x30,0x18,0x0C,0x06,0x00], [0x1E,0x33,0x30,0x18,0x0C,0x00,0x0C,0x00],
    [0x3E,0x63,0x7B,0x7B,0x7B,0x03,0x1E,0x00], [0x0C,0x1E,0x33,0x33,0x3F,0x33,0x33,0x00],
    [0x3F,0x66,0x66,0x3E,0x66,0x66,0x3F,0x00], [0x3C,0x66,0x03,0x03,0x03,0x66,0x3C,0x00],
    [0x1F,0x36,0x66,0x66,0x66,0x36,0x1F,0x00], [0x7F,0x46,0x16,0x1E,0x16,0x46,0x7F,0x00],
    [0x7F,0x46,0x16,0x1E,0x16,0x06,0x0F,0x00], [0x3C,0x66,0x03,0x03,0x73,0x66,0x7C,0x00],
    [0x33,0x33,0x33,0x3F,0x33,0x33,0x33,0x00], [0x1E,0x0C,0x0C,0x0C,0x0C,0x0C,0x1E,0x00],
    [0x78,0x30,0x30,0x30,0x33,0x33,0x1E,0x00], [0x67,0x66,0x36,0x1E,0x36,0x66,0x67,0x00],
    [0x0F,0x06,0x06,0x06,0x46,0x66,0x7F,0x00], [0x63,0x77,0x7F,0x7F,0x6B,0x63,0x63,0x00],
    [0x63,0x67,0x6F,0x7B,0x73,0x63,0x63,0x00], [0x1C,0x36,0x63,0x63,0x63,0x36,0x1C,0x00],
    [0x3F,0x66,0x66,0x3E,0x06,0x06,0x0F,0x00], [0x1E,0x33,0x33,0x33,0x3B,0x1E,0x38,0x00],
    [0x3F,0x66,0x66,0x3E,0x36,0x66,0x67,0x00], [0x1E,0x33,0x07,0x0E,0x38,0x33,0x1E,0x00],
    [0x3F,0x2D,0x0C,0x0C,0x0C,0x0C,0x1E,0x00], [0x33,0x33,0x33,0x33,0x33,0x33,0x3F,0x00],
    [0x33,0x33,0x33,0x33,0x33,0x1E,0x0C,0x00], [0x63,0x63,0x63,0x6B,0x7F,0x77,0x63,0x00],
    [0x63,0x63,0x36,0x1C,0x1C,0x36,0x63,0x00], [0x33,0x33,0x33,0x1E,0x0C,0x0C,0x1E,0x00],
    [0x7F,0x63,0x31,0x18,0x4C,0x66,0x7F,0x00], [0x1E,0x06,0x06,0x06,0x06,0x06,0x1E,0x00],
    [0x03,0x06,0x0C,0x18,0x30,0x60,0x40,0x00], [0x1E,0x18,0x18,0x18,0x18,0x18,0x1E,0x00],
    [0x08,0x1C,0x36,0x63,0x00,0x00,0x00,0x00], [0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xFF],
    [0x0C,0x0C,0x18,0x00,0x00,0x00,0x00,0x00], [0x00,0x00,0x1E,0x30,0x3E,0x33,0x6E,0x00],
    [0x07,0x06,0x06,0x3E,0x66,0x66,0x3B,0x00], [0x00,0x00,0x1E,0x33,0x03,0x33,0x1E,0x00],
    [0x38,0x30,0x30,0x3E,0x33,0x33,0x6E,0x00], [0x00,0x00,0x1E,0x33,0x3F,0x03,0x1E,0x00],
    [0x1C,0x36,0x06,0x0F,0x06,0x06,0x0F,0x00], [0x00,0x00,0x6E,0x33,0x33,0x3E,0x30,0x1F],
    [0x07,0x06,0x36,0x6E,0x66,0x66,0x67,0x00], [0x0C,0x00,0x0E,0x0C,0x0C,0x0C,0x1E,0x00],
    [0x30,0x00,0x30,0x30,0x30,0x33,0x33,0x1E], [0x07,0x06,0x66,0x36,0x1E,0x36,0x67,0x00],
    [0x0E,0x0C,0x0C,0x0C,0x0C,0x0C,0x1E,0x00], [0x00,0x00,0x33,0x7F,0x7F,0x6B,0x63,0x00],
    [0x00,0x00,0x1F,0x33,0x33,0x33,0x33,0x00], [0x00,0x00,0x1E,0x33,0x33,0x33,0x1E,0x00],
    [0x00,0x00,0x3B,0x66,0x66,0x3E,0x06,0x0F], [0x00,0x00,0x6E,0x33,0x33,0x3E,0x30,0x78],
    [0x00,0x00,0x3B,0x6E,0x66,0x06,0x0F,0x00], [0x00,0x00,0x3E,0x03,0x1E,0x30,0x1F,0x00],
    [0x08,0x0C,0x3E,0x0C,0x0C,0x2C,0x18,0x00], [0x00,0x00,0x33,0x33,0x33,0x33,0x6E,0x00],
    [0x00,0x00,0x33,0x33,0x33,0x1E,0x0C,0x00], [0x00,0x00,0x63,0x6B,0x7F,0x7F,0x36,0x00],
    [0x00,0x00,0x63,0x36,0x1C,0x36,0x63,0x00], [0x00,0x00,0x33,0x33,0x33,0x3E,0x30,0x1F],
    [0x00,0x00,0x3F,0x19,0x0C,0x26,0x3F,0x00], [0x38,0x0C,0x0C,0x07,0x0C,0x0C,0x38,0x00],
    [0x18,0x18,0x18,0x00,0x18,0x18,0x18,0x00], [0x07,0x0C,0x0C,0x38,0x0C,0x0C,0x07,0x00],
    [0x6E,0x3B,0x00,0x00,0x00,0x00,0x00,0x00],
];

#[cfg(test)]
mod tests {
    use super::*;

    fn black_count(c: &CoverThumb) -> usize {
        c.bits().iter().map(|b| b.count_ones() as usize).sum()
    }

    #[test]
    fn page_count_and_ranges() {
        assert_eq!(page_count(0), 1);
        assert_eq!(page_count(1), 1);
        assert_eq!(page_count(PER_PAGE), 1);
        assert_eq!(page_count(PER_PAGE + 1), 2);
        assert_eq!(page_range(0, 0), 0..0);
        assert_eq!(page_range(0, 5), 0..0);
        assert_eq!(page_range(4, 0), 0..4);
        assert_eq!(page_range(PER_PAGE, 0), 0..PER_PAGE); // exactly full
        assert_eq!(page_range(PER_PAGE + 2, 1), PER_PAGE..PER_PAGE + 2);
        assert_eq!(page_range(PER_PAGE + 2, 99), PER_PAGE..PER_PAGE + 2); // clamped
        assert_eq!(clamp_page(0, 3), 0);
        assert_eq!(page_of(PER_PAGE), 1);
    }

    #[test]
    fn slots_fit_on_screen_without_overlap() {
        let mut prev: Option<(usize, usize)> = None;
        for s in 0..PER_PAGE {
            let (x, y) = slot_origin(s);
            assert!(x + COVER_W <= SCREEN_W && y + COVER_H <= SCREEN_H);
            if let Some((px, py)) = prev {
                assert!(x != px || y != py);
            }
            prev = Some((x, y));
        }
        assert_eq!(slot_origin(0).0, slot_origin(3).0);
        assert!(slot_origin(1).0 >= slot_origin(0).0 + COVER_W);
        assert!(slot_origin(3).1 >= slot_origin(0).1 + COVER_H);
    }

    #[test]
    fn selection_movement() {
        assert_eq!(move_selection(0, 0, Dir::Down), 0);
        assert_eq!(move_selection(0, 5, Dir::Left), 0);
        assert_eq!(move_selection(4, 5, Dir::Right), 4);
        assert_eq!(move_selection(1, 5, Dir::Right), 2);
        assert_eq!(move_selection(4, 5, Dir::Up), 1);
        assert_eq!(move_selection(1, 5, Dir::Up), 0);
        assert_eq!(move_selection(2, 5, Dir::Down), 4); // short last row
        assert_eq!(move_selection(4, 5, Dir::Down), 4);
        assert_eq!(move_selection(0, 5, Dir::Down), 3);
        assert_eq!(move_selection(99, 5, Dir::Left), 3); // out-of-range sel clamped
    }

    #[test]
    fn wrap_behaviour() {
        assert_eq!(wrap("", 15, 3), Vec::<String>::new());
        assert_eq!(wrap("Hello World", 15, 3), ["Hello World"]);
        assert_eq!(wrap("Hello big wide world", 10, 5), ["Hello big", "wide world"]);
        assert_eq!(wrap("abcdefghijklmnopqrst", 15, 3), ["abcdefghijklmno", "pqrst"]);
        let t = wrap("one two three four five six seven", 7, 2);
        assert_eq!(t.len(), 2);
        assert!(t[1].ends_with("..."));
        assert!(t.iter().all(|l| l.chars().count() <= 7));
        assert_eq!(wrap("é", 15, 1), ["?"]);
    }

    #[test]
    fn fallback_has_double_border() {
        let c = fallback_cover("Dune", "Frank Herbert");
        for x in 0..COVER_W {
            assert!(c.get(x, 0) && c.get(x, COVER_H - 1), "outer x={x}");
            assert!(c.get(x, 3) || x < 3 || x >= COVER_W - 3);
            assert!(c.get(x, COVER_H - 4) || x < 3 || x >= COVER_W - 3);
        }
        for y in 0..COVER_H {
            assert!(c.get(0, y) && c.get(COVER_W - 1, y), "outer y={y}");
            if (3..COVER_H - 3).contains(&y) {
                assert!(c.get(3, y) && c.get(COVER_W - 4, y), "inner y={y}");
            }
        }
        // Gap between the borders is white.
        assert!(!c.get(1, 50) && !c.get(2, 50));
        // Title and author draw pixels.
        assert!(black_count(&c) > black_count(&fallback_cover("", "")));
    }

    #[test]
    fn fallback_empty_and_deterministic() {
        let empty = fallback_cover("", "");
        // Only the two borders: nothing inside the inner frame.
        for y in 4..COVER_H - 4 {
            for x in 4..COVER_W - 4 {
                assert!(!empty.get(x, y));
            }
        }
        assert_eq!(fallback_cover("A", "B"), fallback_cover("A", "B"));
        assert_ne!(fallback_cover("A", "B"), fallback_cover("B", "A"));
        assert_ne!(fallback_cover("A", ""), fallback_cover("A", "B"));
    }

    #[test]
    fn fallback_long_and_unicode_inputs_stay_in_frame() {
        let long = "word ".repeat(200);
        let c = fallback_cover(&long, &long);
        for y in 0..COVER_H {
            // Border columns intact, nothing outside frame (clipping is safe).
            assert!(c.get(0, y) && c.get(COVER_W - 1, y));
        }
        // Text must not touch the inner border's interior margin columns 4..8.
        for y in 4..COVER_H - 4 {
            for x in 4..TEXT_X0 {
                assert!(!c.get(x, y));
            }
        }
        let u = fallback_cover("日本語のタイトル", "Åuthor");
        assert!(black_count(&u) > 0);
        // Round-trips through the cache codec.
        assert_eq!(CoverThumb::decode(&u.encode()).unwrap(), u);
    }

    #[test]
    fn glyph_table_sane() {
        assert_eq!(FONT.len(), 95);
        assert_eq!(glyph(' '), &[0u8; 8]);
        assert_eq!(glyph('\u{1F600}'), glyph('?'));
        assert_ne!(glyph('A'), glyph('B'));
    }
}
