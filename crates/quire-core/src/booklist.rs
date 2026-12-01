//! Book list model: display labels and cursor movement.

use alloc::string::String;

/// Longest label, in characters (one row of a 10 px font on 480 px).
pub const LABEL_CHARS: usize = 44;

/// A one-line label from an EPUB file name.
///
/// Drops the extension and anything from the first `" -- "` (download-site
/// metadata), and keeps to Latin-1 so a bitmap font can draw it.
pub fn label(file_name: &str) -> String {
    let stem = match file_name.len().checked_sub(5) {
        Some(n) if file_name.as_bytes()[n..].eq_ignore_ascii_case(b".epub") => &file_name[..n],
        _ => file_name,
    };
    let title = match stem.split_once(" -- ") {
        Some((title, _)) if !title.trim().is_empty() => title,
        _ => stem,
    };

    let mut out = String::new();
    let mut chars = title.trim().chars().map(|c| match c {
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201C}' | '\u{201D}' => '"',
        '\u{2010}'..='\u{2015}' => '-',
        ' '..='~' | '\u{A0}'..='\u{FF}' => c,
        _ => '?',
    });
    out.extend(chars.by_ref().take(LABEL_CHARS));
    if chars.next().is_some() {
        for _ in 0..3 {
            out.pop();
        }
        out.push_str("...");
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
    Up,
    Down,
    PageUp,
    PageDown,
}

/// New cursor position. Single steps wrap around; page jumps stop at the ends.
pub fn step(selected: usize, total: usize, per_page: usize, m: Move) -> usize {
    let Some(last) = total.checked_sub(1) else {
        return 0;
    };
    let selected = selected.min(last);
    match m {
        Move::Up => selected.checked_sub(1).unwrap_or(last),
        Move::Down => {
            if selected == last {
                0
            } else {
                selected + 1
            }
        }
        Move::PageUp => selected.saturating_sub(per_page),
        Move::PageDown => selected.saturating_add(per_page).min(last),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_drop_extension_and_site_metadata() {
        assert_eq!(label("Dust -- Hugh Howey -- 101.EPUB"), "Dust");
        assert_eq!(label("Isles.epub"), "Isles");
        assert_eq!(label(" -- odd.epub"), "-- odd");
    }

    #[test]
    fn labels_are_latin1_and_bounded() {
        assert_eq!(label("Anna’s – “Café” 本.epub"), "Anna's - \"Café\" ?");
        let long = label(&"é".repeat(200));
        assert_eq!(long.chars().count(), LABEL_CHARS);
        assert!(long.ends_with("..."));
        let exact = "a".repeat(LABEL_CHARS);
        assert_eq!(label(&exact), exact);
    }

    #[test]
    fn cursor_moves() {
        assert_eq!(step(0, 50, 20, Move::Up), 49);
        assert_eq!(step(49, 50, 20, Move::Down), 0);
        assert_eq!(step(5, 50, 20, Move::PageUp), 0);
        assert_eq!(step(45, 50, 20, Move::PageDown), 49);
        assert_eq!(step(3, 50, 20, Move::PageDown), 23);
        for m in [Move::Up, Move::Down, Move::PageUp, Move::PageDown] {
            assert_eq!(step(0, 0, 20, m), 0);
            assert_eq!(step(9, 1, 20, m), 0);
        }
    }
}
