//! Whole-card book discovery.
//!
//! The walk is filesystem-agnostic: the firmware drives it with FAT, tests
//! with `std::fs`. Memory is bounded by the number of directories waiting to
//! be visited, never by the number or size of files.

use alloc::vec::Vec;

/// Deepest directory level searched (the root is level 0).
pub const MAX_DEPTH: usize = 4;
/// Most directories queued at once; further ones are counted as skipped.
pub const MAX_PENDING_DIRS: usize = 512;

/// One directory entry. `key` is whatever the source needs to reopen it.
pub struct Entry<'a, K> {
    pub name: &'a str,
    pub key: K,
    pub is_dir: bool,
    pub size: u32,
}

pub trait DirSource {
    type Key: Clone;
    type Error;

    /// Visit every entry of the directory at `path` (empty = root).
    fn list(
        &mut self,
        path: &[Self::Key],
        visit: &mut dyn FnMut(Entry<'_, Self::Key>),
    ) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub books: u32,
    pub dirs: u32,
    /// Directories not searched: unreadable, too deep or over the queue limit.
    pub skipped_dirs: u32,
}

/// Dot files (`.Trash-1000`, `.crosspoint`, macOS `._x.epub`) and the Windows
/// system folder never hold books.
pub fn is_hidden(name: &str) -> bool {
    name.starts_with('.') || name.eq_ignore_ascii_case("System Volume Information")
}

pub fn is_book(name: &str) -> bool {
    let b = name.as_bytes();
    !is_hidden(name) && b.len() > 5 && b[b.len() - 5..].eq_ignore_ascii_case(b".epub")
}

/// Call `on_book` with the parent path and entry of every EPUB on the card.
/// Only a failure to read the root is an error.
pub fn scan<S: DirSource>(
    src: &mut S,
    on_book: &mut dyn FnMut(&[S::Key], &Entry<'_, S::Key>),
) -> Result<ScanStats, S::Error> {
    let mut stats = ScanStats::default();
    let mut pending: Vec<Vec<S::Key>> = Vec::new();
    pending.push(Vec::new());

    while let Some(path) = pending.pop() {
        let result = src.list(&path, &mut |e| {
            if e.is_dir {
                if is_hidden(e.name) {
                } else if path.len() >= MAX_DEPTH || pending.len() >= MAX_PENDING_DIRS {
                    stats.skipped_dirs += 1;
                } else {
                    let mut child = path.clone();
                    child.push(e.key.clone());
                    pending.push(child);
                }
            } else if is_book(e.name) {
                stats.books += 1;
                on_book(&path, &e);
            }
        });
        match result {
            Ok(()) => stats.dirs += 1,
            Err(err) if path.is_empty() => return Err(err),
            Err(_) => stats.skipped_dirs += 1,
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_names() {
        assert!(is_book("Dune.epub"));
        assert!(is_book("Dune.EPUB"));
        assert!(is_book("Anna’s Archive.ePub"));
        for no in [".epub", "._Dune.epub", "Dune.mobi", "Dune.pdf", "epub", "é.pub"] {
            assert!(!is_book(no), "{no}");
        }
    }

    #[test]
    fn hidden_names() {
        assert!(is_hidden(".crosspoint"));
        assert!(is_hidden("system volume information"));
        assert!(!is_hidden("Tolkien, J.R.R_"));
    }
}
