//! Multipart/form-data streaming parser, upload sink trait, and embedded
//! transfer HTML.
//!
//! # Multipart parser
//!
//! [`MpParser`] processes arbitrary incoming byte slices incrementally through
//! a small state machine.  Body bytes are forwarded to a caller-supplied
//! [`WriteSink`] — the parser never buffers an entire upload in RAM.
//!
//! The parser validates that uploaded files have an `.epub` extension and
//! rejects non-`.epub` uploads **before** any body bytes are written to the
//! sink.
//!
//! # Embedded transfer HTML
//!
//! [`TRANSFER_HTML`] is a zero-dependency HTML page that provides a
//! drag-and-drop upload zone, a book listing, and per-book deletion buttons.

use alloc::string::String;
use alloc::vec::Vec;

// ------------------------------------------------------------------- HTML

/// Zero-dependency web UI for uploading, listing and deleting books.
pub const TRANSFER_HTML: &str = include_str!("../assets/transfer.html");

// ---------------------------------------------------------------- Constants

/// Maximum bytes we buffer for header lines.
pub const MAX_HEADER_BYTES: usize = 512;

const CR: u8 = b'\r';
const LF: u8 = b'\n';
const DASH: u8 = b'-';

// ---------------------------------------------------------------- Errors

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferError {
    BadRequest,
    NotEpub,
    HeaderTooLong,
    Truncated,
    Sink,
}

// ---------------------------------------------------------------- WriteSink

pub trait WriteSink {
    fn write(&mut self, buf: &[u8]) -> Result<(), TransferError>;
    fn close(&mut self) -> Result<(), TransferError>;
}

// ---------------------------------------------------------------- Parser

#[derive(PartialEq)]
enum State {
    Start,
    Headers,
    Body,
    Tail,
    Done,
}

pub struct MpParser<'a, S: WriteSink> {
    boundary: &'a [u8],
    state: State,
    sink: &'a mut S,
    pending: Vec<u8>,
    header_buf: Vec<u8>,
    filename: Option<String>,
}

impl<'a, S: WriteSink> MpParser<'a, S> {
    pub fn new(boundary: &'a [u8], sink: &'a mut S) -> Self {
        Self {
            boundary: boundary,
            state: State::Start,
            sink,
            pending: Vec::with_capacity(96),
            header_buf: Vec::with_capacity(128),
            filename: None,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Result<(), TransferError> {
        for i in 0..chunk.len() {
            let Ok(()) = self.feed_byte(chunk[i]) else {
                return Err::<(), TransferError>(TransferError::BadRequest);
            };
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<(), TransferError> {
        if self.state == State::Done {
            return Ok(());
        }
        if self.state == State::Body && !self.pending.is_empty() {
            let pending_ref: &[u8] = &self.pending[0..self.pending.len()];
            let Ok(()) = self.sink.write(pending_ref) else {
                return Err::<(), TransferError>(TransferError::Sink);
            };
            self.pending.truncate(0);
        }
        Err::<(), TransferError>(TransferError::Truncated)
    }

    pub fn filename(&self) -> Option<&str> {
        match self.filename {
            Some(ref s) => Some(s.as_str()),
            None => None,
        }
    }

    pub fn is_done(&self) -> bool {
        self.state == State::Done
    }

    // ---- internal

    fn feed_byte(&mut self, byte: u8) -> Result<(), TransferError> {
        match self.state {
            State::Start => self.feed_start(byte),
            State::Headers => self.feed_headers(byte),
            State::Body => self.feed_body(byte),
            State::Tail => self.feed_tail(byte),
            State::Done => Ok(()),
        }
    }

    fn feed_start(&mut self, byte: u8) -> Result<(), TransferError> {
        self.pending.push(byte);
        // Look for --boundary\r\n at the end of pending
        let pat = 2 + self.boundary.len() + 2; // --B\r\n
        if self.try_match(pat) {
            self.pending.truncate(0);
            self.header_buf.truncate(0);
            self.state = State::Headers;
            return Ok(());
        }
        if self.pending.len() > 2 + pat {
            self.state = State::Done;
            Err::<(), TransferError>(TransferError::BadRequest)
        } else {
            Ok(())
        }
    }

    fn feed_headers(&mut self, byte: u8) -> Result<(), TransferError> {
        self.header_buf.push(byte);
        if self.header_buf.len() > MAX_HEADER_BYTES {
            self.state = State::Done;
            return Err::<(), TransferError>(TransferError::HeaderTooLong);
        }
        // Check for \r\n\r\n
        let hlen = self.header_buf.len();
        if hlen >= 4
            && self.header_buf[hlen - 4] == CR
            && self.header_buf[hlen - 3] == LF
            && self.header_buf[hlen - 2] == CR
            && self.header_buf[hlen - 1] == LF
        {
            self.parse_filename();
            if !self.check_epub() {
                self.state = State::Done;
                return Err::<(), TransferError>(TransferError::NotEpub);
            }
            self.header_buf.truncate(0);
            self.pending.truncate(0);
            self.state = State::Body;
        }
        Ok(())
    }

    fn feed_body(&mut self, byte: u8) -> Result<(), TransferError> {
        let marker = 4 + self.boundary.len(); // \r\n--B
        self.pending.push(byte);
        if self.pending.len() >= marker && self.try_match(marker) {
            let pl = self.pending.len();
            let body_end = pl - marker;
            if body_end > 0 {
                let Ok(()) = self.sink.write(&*&self.pending[0..body_end]) else {
                    return Err::<(), TransferError>(TransferError::Sink);
                };
            }
            self.compact(body_end);
            self.state = State::Tail;
            return Ok(());
        }
        if self.pending.len() > marker {
            let excess = self.pending.len() - marker;
            let Ok(()) = self.sink.write(&*&self.pending[0..excess]) else {
                return Err::<(), TransferError>(TransferError::Sink);
            };
            self.compact(excess);
        }
        Ok(())
    }

    /// After matching `\r\n--boundary`, the remaining bytes in `pending`
    /// start with the marker.  We check the bytes that follow:
    ///
    ///   `--\r\n` → closing boundary (done)
    ///   `\r\n`    → next part (back to headers)
    fn feed_tail(&mut self, byte: u8) -> Result<(), TransferError> {
        self.pending.push(byte);
        let pl = self.pending.len();
        let marker = 4 + self.boundary.len(); // \r\n--B

        // Closing: marker + -- + \r\n
        if pl >= marker + 4 {
            if self.pending[marker] == DASH && self.pending[marker + 1] == DASH
                && self.pending[marker + 2] == CR && self.pending[marker + 3] == LF
            {
                let Ok(()) = self.sink.close() else {
                    return Err::<(), TransferError>(TransferError::Sink);
                };
                self.pending.truncate(0);
                self.state = State::Done;
                return Ok(());
            }
        }

        // Next part: marker + \r\n
        if pl >= marker + 2 {
            if self.pending[marker] == CR && self.pending[marker + 1] == LF {
                let Ok(()) = self.sink.close() else {
                    return Err::<(), TransferError>(TransferError::Sink);
                };
                self.pending.truncate(0);
                self.header_buf.truncate(0);
                self.filename = None;
                self.state = State::Headers;
                return Ok(());
            }
        }

        // Wait for more bytes or reject garbage
        if pl > marker + 6 {
            self.state = State::Done;
            Err::<(), TransferError>(TransferError::BadRequest)
        } else {
            Ok(())
        }
    }

    /// Check whether the suffix of `pending` matches either `\r\n--boundary`
    /// or `--boundary\r\n`.
    fn try_match(&self, want: usize) -> bool {
        let pl = self.pending.len();
        if pl < want { return false; }
        let s = pl - want;
        if pl >= s + 2 && self.pending[s] == DASH && self.pending[s + 1] == DASH {
            // --boundary\r\n
            let bl = self.boundary.len();
            pl >= s + 2 + bl + 2
                && self.bytes_eq(s + 2, bl)
                && self.pending[s + 2 + bl] == CR
                && self.pending[s + 3 + bl] == LF
        } else if pl >= s + 2 && self.pending[s] == CR && self.pending[s + 1] == LF {
            // \r\n--boundary
            let bl = self.boundary.len();
            pl >= s + 4 + bl
                && self.pending[s + 2] == DASH
                && self.pending[s + 3] == DASH
                && self.bytes_eq(s + 4, bl)
        } else {
            false
        }
    }

    fn bytes_eq(&self, start: usize, len: usize) -> bool {
        if start + len > self.pending.len() {
            return false;
        }
        for i in 0..len {
            if self.pending[start + i] != self.boundary[i] {
                return false;
            }
        }
        true
    }

    fn compact(&mut self, n: usize) {
        let keep = self.pending.len() - n;
        for i in 0..keep {
            self.pending[i] = self.pending[n + i];
        }
        self.pending.truncate(keep);
    }

    fn parse_filename(&mut self) {
        let hdr = &*&self.header_buf[0..self.header_buf.len()];
        let needle: &[u8] = &[b'f', b'i', b'l', b'e', b'n', b'a', b'm', b'e', b'=', b'"'];
        let hlen = hdr.len();
        if hlen < needle.len() {
            return;
        }
        let mut pos = 0;
        while pos + needle.len() <= hlen {
            if hdr[pos] != needle[0] {
                pos += 1;
                continue;
            }
            let mut matched = true;
            for j in 1..needle.len() {
                if hdr[pos + j] != needle[j] {
                    matched = false;
                    pos += 1;
                    break;
                }
            }
            if !matched {
                continue;
            }
            pos += needle.len();
            let mut fbytes: Vec<u8> = Vec::with_capacity(64);
            while pos < hlen && hdr[pos] != b'"' {
                fbytes.push(hdr[pos]);
                pos += 1;
            }
            if !fbytes.is_empty() {
                let Ok(s) = core::str::from_utf8(&*&fbytes[0..fbytes.len()])
                    .map(|b: &str| String::from(b))
                    .map_err(|_| TransferError::BadRequest) else {
                    return;
                };
                self.filename = Some(s);
            }
            break;
        }
    }

    fn check_epub(&self) -> bool {
        match self.filename {
            None => true,
            Some(ref s) => {
                let bytes = s.as_bytes();
                let elen: usize = 5;
                bytes.len() >= elen
                    && bytes[bytes.len() - 5] == b'.'
                    && bytes[bytes.len() - 4] == b'e'
                    && bytes[bytes.len() - 3] == b'p'
                    && bytes[bytes.len() - 2] == b'u'
                    && bytes[bytes.len() - 1] == b'b'
            }
        }
    }
}

// ------------------------------------------------------------------- Tests

#[cfg(test)]
mod tests {
    use super::*;

    struct CollectSink {
        data: Vec<u8>,
        closed: bool,
    }

    impl CollectSink {
        fn new() -> Self {
            Self { data: Vec::with_capacity(1024), closed: false }
        }
    }

    impl WriteSink for CollectSink {
        fn write(&mut self, buf: &[u8]) -> Result<(), TransferError> {
            for i in 0..buf.len() {
                self.data.push(buf[i]);
            }
            Ok(())
        }
        fn close(&mut self) -> Result<(), TransferError> {
            self.closed = true;
            Ok(())
        }
    }

    fn make_multipart(boundary: &str, filename: &str, body: &[u8]) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::with_capacity(256);
        // --boundary\r\n
        v.push(DASH); v.push(DASH);
        for i in 0..boundary.len() { v.push(boundary.as_bytes()[i]); }
        v.push(CR); v.push(LF);
        // Content-Disposition header
        let hdr = String::from("Content-Disposition: form-data; name=\"file\"; filename=\"");
        for i in 0..hdr.len() { v.push(hdr.as_bytes()[i]); }
        for i in 0..filename.len() { v.push(filename.as_bytes()[i]); }
        v.push(b'"'); v.push(CR); v.push(LF);
        v.push(CR); v.push(LF);
        // Body
        for i in 0..body.len() { v.push(body[i]); }
        // \r\n--boundary--\r\n
        v.push(CR); v.push(LF);
        v.push(DASH); v.push(DASH);
        for i in 0..boundary.len() { v.push(boundary.as_bytes()[i]); }
        v.push(DASH); v.push(DASH);
        v.push(CR); v.push(LF);
        v
    }

    fn feed_chunked(parser: &mut MpParser<'_, CollectSink>, data: &[u8], cs: usize) -> Result<(), TransferError> {
        let mut off: usize = 0;
        while off < data.len() {
            let end = (off + cs).min(data.len());
            let Ok(()) = parser.feed(&*&data[off..end]) else {
                return Err::<(), TransferError>(TransferError::BadRequest);
            };
            off = end;
        }
        parser.finish()
    }

    #[test]
    fn one_byte_chunks_valid_epub() {
        let boundary = "BOUNDARY";
        let content: &[u8] = &[0x50, 0x4b, 0x03, 0x04];
        let data = make_multipart(boundary, "book.epub", content);
        let mut sink = CollectSink::new();
        let mut parser = MpParser::new(boundary.as_bytes(), &mut sink);
        let result = feed_chunked(&mut parser, &*&data[0..data.len()], 1);
        assert!(result.is_ok(), "1-byte chunks should succeed");
        assert!(parser.is_done(), "parser should be done");
        assert!(sink.closed, "sink should be closed");
        assert_eq!(sink.data.len(), content.len(), "body length");
        for i in 0..content.len() {
            assert_eq!(sink.data[i], content[i], "byte {i} mismatch");
        }
    }

    #[test]
    fn one_byte_chunks_rejects_non_epub() {
        let boundary = "BOUNDARY";
        let data = make_multipart(boundary, "book.txt", &[0x50]);
        let mut sink = CollectSink::new();
        let mut parser = MpParser::new(boundary.as_bytes(), &mut sink);
        let result = feed_chunked(&mut parser, &*&data[0..data.len()], 1);
        assert!(result.is_err(), "non-EPUB rejected");
        assert!(sink.data.is_empty(), "no body bytes");
    }

    #[test]
    fn irregular_chunks_valid_epub() {
        let boundary = "TEST-BOUNDARY";
        let content: &[u8] = &[0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x08, 0x00];
        let data = make_multipart(boundary, "novel.epub", content);
        let sizes: [usize; 6] = [2, 3, 5, 7, 11, 13];
        for cs in sizes {
            let mut sink = CollectSink::new();
            let mut parser = MpParser::new(boundary.as_bytes(), &mut sink);
            let result = feed_chunked(&mut parser, &*&data[0..data.len()], cs);
            assert!(result.is_ok(), "fail at cs={cs}");
            assert!(parser.is_done(), "not done at cs={cs}");
            assert!(sink.closed, "not closed at cs={cs}");
            assert_eq!(sink.data.len(), content.len(), "len cs={cs}");
            for i in 0..content.len() {
                assert_eq!(sink.data[i], content[i], "byte {i} at cs={cs}");
            }
        }
    }

    #[test]
    fn empty_body_epub() {
        let data = make_multipart("B", "e.epub", &[]);
        let mut sink = CollectSink::new();
        let mut parser = MpParser::new(&[b'B'], &mut sink);
        let result = feed_chunked(&mut parser, &*&data[0..data.len()], 1);
        assert!(result.is_ok());
        assert!(sink.data.is_empty());
        assert!(sink.closed);
    }

    #[test]
    fn rejects_garbage() {
        let mut sink = CollectSink::new();
        let mut parser = MpParser::new(&[b'X'], &mut sink);
        let result = feed_chunked(&mut parser, &[b'g', b'a', b'r', b'b'], 2);
        assert!(result.is_err());
    }

    #[test]
    fn rejects_truncated() {
        let boundary = "B";
        let mut data: Vec<u8> = Vec::with_capacity(32);
        data.push(DASH); data.push(DASH);
        data.push(b'B');
        data.push(CR); data.push(LF);
        data.push(CR); data.push(LF);
        data.push(0x50);
        let mut sink = CollectSink::new();
        let mut parser = MpParser::new(boundary.as_bytes(), &mut sink);
        match parser.feed(&*&data[0..data.len()]) {
            Ok(()) => {},
            Err(_) => { assert!(false, "feed should succeed"); return; },
        };
        assert!(parser.finish().is_err(), "truncation detected");
    }

    #[test]
    fn exposes_filename() {
        let data = make_multipart("BOUNDARY", "moby-dick.epub", &[0x50]);
        let mut sink = CollectSink::new();
        let mut parser = MpParser::new(&[b'B', b'O', b'U', b'N', b'D', b'A', b'R', b'Y'], &mut sink);
        match feed_chunked(&mut parser, &*&data[0..data.len()], 5) {
            Ok(()) => {},
            Err(_) => { assert!(false); return; },
        };
        match parser.filename() {
            Some(ref f) => {
                let expected: &str = "moby-dick.epub";
                assert!(f.len() == expected.len());
                for i in 0..f.len() {
                    assert!(f.as_bytes()[i] == expected.as_bytes()[i]);
                }
            },
            None => assert!(false, "filename missing"),
        }
    }

}