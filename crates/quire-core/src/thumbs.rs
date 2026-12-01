//! Cover thumbnails for the grid, made once per book and cached on the card.
//!
//! A thumbnail is filed under a hash of the book's path and size, so finding it
//! never means reading the book.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use crate::cache::{CoverThumb, COVER_H, COVER_W};
use crate::epub::{Epub, EpubError, Source};
use crate::grid;
use crate::picture::{self, Tones};

/// Cache file name (8.3) for the book at `path`.
pub fn file_name(path: &str, size: u32) -> String {
    let mut hash = 0x811c_9dc5u32;
    for b in path.bytes().chain(size.to_le_bytes()) {
        hash = (hash ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    format!("{hash:08X}.BIN")
}

/// Bumped when thumbnails are made differently, so old ones are remade.
const STYLE: u8 = 2;

/// `style u8 | size u32 | path length u8 | path | CoverThumb`.
pub fn encode(path: &str, size: u32, thumb: &CoverThumb) -> Vec<u8> {
    let path = &path.as_bytes()[..path.len().min(255)];
    let mut out = Vec::with_capacity(6 + path.len() + CoverThumb::ENCODED_LEN);
    out.push(STYLE);
    out.extend_from_slice(&size.to_le_bytes());
    out.push(path.len() as u8);
    out.extend_from_slice(path);
    out.extend_from_slice(&thumb.encode());
    out
}

/// `None` if the record is damaged, out of date, or for another book whose
/// name hashed the same.
pub fn decode(record: &[u8], path: &str, size: u32) -> Option<CoverThumb> {
    let (&style, record) = record.split_first()?;
    let (head, rest) = record.split_at_checked(5)?;
    let (stored, thumb) = rest.split_at_checked(head[4].into())?;
    if style != STYLE || head[..4] != size.to_le_bytes() || stored != path.as_bytes() {
        return None;
    }
    CoverThumb::decode(thumb).ok()
}

type KeepGoing<'a> = RefCell<&'a mut dyn FnMut() -> bool>;

/// A source whose every read first asks whether to carry on.
struct Interruptible<'a, 'k, S> {
    inner: S,
    keep_going: &'a KeepGoing<'k>,
    stopped: &'a Cell<bool>,
}

impl<S: Source> Source for Interruptible<'_, '_, S> {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, EpubError> {
        if self.stopped.get() || !(self.keep_going.borrow_mut())() {
            self.stopped.set(true);
            return Err(EpubError::Io);
        }
        self.inner.read_at(offset, buf)
    }
}

/// Make a book's thumbnail from its cover picture, or from its title and
/// author if it has none that can be drawn. `keep_going` is asked before every
/// read of the book; `None` if it said stop.
pub fn make<S: Source>(
    source: S,
    keep_going: &mut dyn FnMut() -> bool,
) -> Result<Option<CoverThumb>, EpubError> {
    let keep_going: KeepGoing<'_> = RefCell::new(keep_going);
    let stopped = Cell::new(false);
    let source = Interruptible {
        inner: source,
        keep_going: &keep_going,
        stopped: &stopped,
    };
    let made = render(source);
    if stopped.get() {
        return Ok(None);
    }
    made.map(Some)
}

fn render<S: Source>(source: S) -> Result<CoverThumb, EpubError> {
    let mut epub = Epub::open(source)?;
    if let Some(path) = epub.metadata.cover.clone() {
        if picture::is_jpeg_name(&path) {
            let mut thumb = CoverThumb::blank();
            let drawn = epub.open_entry(&path).map(|entry| {
                picture::draw_jpeg(
                    entry,
                    COVER_W as u16,
                    COVER_H as u16,
                    Tones::Crisp,
                    &mut |x, y, level| thumb.set(x.into(), y.into(), level == 0),
                )
            });
            // A broken cover is not a broken book.
            if let Ok(Ok(())) = drawn {
                return Ok(thumb);
            }
        }
    }
    let metadata = &epub.metadata;
    Ok(grid::fallback_cover(&metadata.title, &metadata.author))
}
