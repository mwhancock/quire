//! Remembering which book to reopen at start-up.

use alloc::string::String;
use core::fmt::Write;

use esp_println::println;

use crate::library_screen::Book;
use crate::progress::{LastRead, LastStore};
use crate::storage::Card;

pub struct LastBook {
    /// `None` if the record could not be read: never overwrite it.
    store: Option<LastStore>,
    saved: Option<LastRead>,
}

/// The book's 8.3 path, which stays the same until the card is rewritten.
pub fn path_of(book: &Book) -> String {
    let mut path = String::new();
    for name in &book.dir {
        let _ = write!(path, "{name}/");
    }
    let _ = write!(path, "{}", book.file);
    path
}

impl LastBook {
    /// Also returns the remembered book's place in `books`, and whether to
    /// open it now.
    pub fn load(card: Option<&Card>, books: &[Book]) -> (Self, Option<(usize, bool)>) {
        let (store, saved) = match card.map(Card::load_last) {
            Some(Ok((store, saved))) => (Some(store), saved),
            Some(Err(e)) => {
                println!("last book unreadable: {e:?}");
                (None, None)
            }
            None => (None, None),
        };
        let mut this = Self { store, saved };

        let Some(last) = this.saved.clone() else {
            return (this, None);
        };
        let Some(index) = books.iter().position(|b| path_of(b) == last.path) else {
            println!("last book is gone: {}", last.path);
            return (this, None);
        };
        // Mark the attempt before making it: if opening crashes the device,
        // the next start shows the list instead of crashing again. Without
        // that mark on the card, don't try.
        let open = !last.reopening
            && this.save(
                card,
                LastRead {
                    path: last.path,
                    reopening: true,
                },
            );
        println!("last book: {} reopen={open}", books[index].label);
        (this, Some((index, open)))
    }

    /// Call after a book has opened successfully.
    pub fn opened(&mut self, card: Option<&Card>, book: &Book) {
        let last = LastRead {
            path: path_of(book),
            reopening: false,
        };
        if self.saved.as_ref() != Some(&last) {
            self.save(card, last);
        }
    }

    fn save(&mut self, card: Option<&Card>, last: LastRead) -> bool {
        let (Some(card), Some(store)) = (card, &mut self.store) else {
            return false;
        };
        match card.save_last(store, &last) {
            Ok(()) => {
                self.saved = Some(last);
                true
            }
            Err(e) => {
                println!("saving last book failed: {e:?}");
                false
            }
        }
    }
}
