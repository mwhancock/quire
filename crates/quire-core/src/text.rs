//! Fitting book text to a Latin-1 monospace bitmap font.

use alloc::string::String;

use crate::layout::Metrics;

/// Glyph cell and line pitch of the 10x20 font.
pub const GLYPH_W: u16 = 10;
pub const LINE_H: u16 = 24;

/// Append what the font draws for `c`: itself, a look-alike, nothing, or `?`.
pub fn push_glyphs(out: &mut String, c: char) {
    match c {
        ' '..='~' | '\u{A1}'..='\u{AC}' | '\u{AE}'..='\u{FF}' => out.push(c),
        '\u{A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\t' => out.push(' '),
        // Soft hyphen and zero-width characters.
        '\u{AD}' | '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}' => {}
        '\u{2018}' | '\u{2019}' => out.push('\''),
        '\u{201C}' | '\u{201D}' => out.push('"'),
        '\u{2010}'..='\u{2015}' | '\u{2212}' => out.push('-'),
        '\u{2026}' => out.push_str("..."),
        _ => out.push('?'),
    }
}

pub fn to_glyphs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        push_glyphs(&mut out, c);
    }
    out
}

/// Number of cells `push_glyphs` fills for `c`.
fn cells(c: char) -> u16 {
    match c {
        '\u{AD}' | '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}' => 0,
        '\u{2026}' => 3,
        _ => 1,
    }
}

/// Pagination metrics that match what is drawn.
#[derive(Clone, Copy, Debug)]
pub struct MonoMetrics;

impl Metrics for MonoMetrics {
    fn advance(&self, c: char, _bold: bool) -> u16 {
        cells(c) * GLYPH_W
    }
    fn line_height(&self) -> u16 {
        LINE_H
    }
    fn id(&self) -> u32 {
        (GLYPH_W as u32) << 16 | LINE_H as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_width_equals_drawn_width() {
        let sample = "a é\u{A0}\u{AD}\u{200B}\u{2019}\u{2014}\u{2026}本\u{FEFF}\u{2009}~";
        for c in sample.chars() {
            let drawn = to_glyphs(&String::from(c)).chars().count() as u16;
            assert_eq!(MonoMetrics.advance(c, false), drawn * GLYPH_W, "{c:?}");
        }
    }

    #[test]
    fn replaces_what_the_font_lacks() {
        assert_eq!(to_glyphs("“Hi”… caf\u{AD}é — 本"), "\"Hi\"... café - ?");
    }
}
