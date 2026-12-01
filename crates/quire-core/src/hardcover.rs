//! Lightweight Hardcover.app GraphQL sync.
//!
//! This module owns three hardware-independent pieces of the Hardcover
//! integration:
//!
//! 1. **Request building** — [`book_lookup_request`] and [`progress_request`]
//!    produce compact GraphQL bodies ([`GraphqlRequest::body`]) with a small
//!    inline JSON writer. No HTTP client lives here; the firmware posts the
//!    returned `String` with whatever tiny TLS stack it already uses.
//! 2. **Response parsing** — [`parse_book_lookup`] and
//!    [`parse_progress_response`] read only the fields the reader needs using a
//!    bounded, dependency-free [`Json`] parser.
//! 3. **Offline queueing** — [`SyncQueue`] keeps the most recent progress
//!    update per book (deduplicated and capped), encodes it to a compact
//!    binary record, and persists it as `sync_queue.bin` on the SD card when
//!    the `std` feature is enabled. [`SyncQueue::flush`] drains the queue
//!    through a [`SyncTransport`] once the network is back.
//!
//! Reading progress is queued, never blocking on Wi-Fi (SPEC core feature 6).
//! The GraphQL documents are kept in constants so a future schema change is a
//! one-line edit rather than a call-site rewrite.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

// --------------------------------------------------------------- Constants

/// Hardcover's GraphQL endpoint (POST JSON only).
pub const HARDCOVER_ENDPOINT: &str = "https://api.hardcover.app/v1/graphql";

/// SD filename the offline queue is stored under.
pub const SYNC_QUEUE_FILE: &str = "sync_queue.bin";

/// Header version byte for the `sync_queue.bin` record.
pub const SYNC_QUEUE_VERSION: u8 = 1;

/// Upper bound on queued updates. Because the queue keeps one entry per book,
/// this also bounds the number of books with unsynced progress.
pub const MAX_QUEUE_ENTRIES: usize = 16;

/// Maximum title/author bytes inlined into a lookup request.
pub const MAX_LOOKUP_TITLE_BYTES: usize = 96;
pub const MAX_LOOKUP_AUTHOR_BYTES: usize = 64;

/// Recursion limit for the JSON parser (defends the small ESP32 stack).
pub const MAX_JSON_DEPTH: usize = 16;

/// GraphQL document used to resolve a book to its Hardcover id.
///
/// Expected response shape:
/// `{"data":{"books":[{"id":1,"title":"…","author_name":"…"}]}}`.
pub const BOOK_LOOKUP_QUERY: &str = r#"query BookLookup($title: String!, $author: String!) {
  books(
    where: {title: {_ilike: $title}, author_name: {_ilike: $author}}
    limit: 1
  ) {
    id
    title
    author_name
  }
}"#;

/// GraphQL document that writes reading status and percentage progress.
///
/// Expected response shape:
/// `{"data":{"update_user_book":{"id":1,"progress":42,"status_id":2}}}`.
pub const PROGRESS_MUTATION: &str = r#"mutation UpdateProgress($userBookId: Int!, $statusId: Int!, $progress: Int!) {
  update_user_book(
    id: $userBookId
    object: {status_id: $statusId, progress: $progress}
  ) {
    id
    progress
    status_id
  }
}"#;

// ------------------------------------------------------------------ Errors

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HardcoverError {
    /// The bytes were not valid JSON.
    Json,
    /// Valid JSON, but not the shape this module needs.
    Malformed,
    /// The GraphQL response carried a non-empty `errors` array.
    Graphql(String),
    /// Unknown `sync_queue.bin` version byte.
    BadVersion(u8),
    /// Queue length or a field value was out of range.
    BadField,
    /// Network/transport failure (returned by a [`SyncTransport`]).
    Transport,
    /// Filesystem failure while loading/saving the queue (`std` only).
    Io,
}

// -------------------------------------------------------------------- JSON

/// Minimal JSON value. Used both to build request bodies and to parse the few
/// fields plucked from GraphQL responses.
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// Parse a complete JSON document.
    pub fn parse(text: &str) -> Result<Json, HardcoverError> {
        let mut p = Parser { bytes: text.as_bytes(), pos: 0, depth: 0 };
        p.skip_ws();
        let value = p.value()?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err(HardcoverError::Json);
        }
        Ok(value)
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Json::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Exact non-negative integer value, or `None` for fractions/negatives.
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            // `f64::fract` is std-only; compare against a round-trip cast instead.
            Json::Number(n) if n.is_finite() && *n >= 0.0 && *n < 18_446_744_073_709_551_616.0 => {
                let truncated = *n as u64;
                if truncated as f64 == *n {
                    Some(truncated)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Serialize this value as compact JSON.
    pub fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(true) => out.push_str("true"),
            Json::Bool(false) => out.push_str("false"),
            Json::Number(n) => write_number(*n, out),
            Json::String(s) => write_json_string(s, out),
            Json::Array(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Json::Object(fields) => {
                out.push('{');
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(k, out);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_number(n: f64, out: &mut String) {
    // `core`'s `Display for f64` prints whole values without a decimal point
    // and never uses scientific notation, so it already emits valid JSON.
    let _ = write!(out, "{}", n);
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self) -> Result<Json, HardcoverError> {
        self.skip_ws();
        match self.peek().ok_or(HardcoverError::Json)? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(Json::String(self.string()?)),
            b't' => {
                self.literal(b"true")?;
                Ok(Json::Bool(true))
            }
            b'f' => {
                self.literal(b"false")?;
                Ok(Json::Bool(false))
            }
            b'n' => {
                self.literal(b"null")?;
                Ok(Json::Null)
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err(HardcoverError::Json),
        }
    }

    fn literal(&mut self, lit: &[u8]) -> Result<(), HardcoverError> {
        let end = self.pos + lit.len();
        if end > self.bytes.len() || &self.bytes[self.pos..end] != lit {
            return Err(HardcoverError::Json);
        }
        self.pos = end;
        Ok(())
    }

    fn enter(&mut self) -> Result<(), HardcoverError> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(HardcoverError::Json);
        }
        Ok(())
    }

    fn object(&mut self) -> Result<Json, HardcoverError> {
        self.enter()?;
        self.pos += 1; // '{'
        let mut fields = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Json::Object(fields));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(HardcoverError::Json);
            }
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(HardcoverError::Json);
            }
            self.pos += 1;
            let value = self.value()?;
            fields.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Json::Object(fields));
                }
                _ => return Err(HardcoverError::Json),
            }
        }
    }

    fn array(&mut self) -> Result<Json, HardcoverError> {
        self.enter()?;
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Json::Array(items));
        }
        loop {
            let value = self.value()?;
            items.push(value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Json::Array(items));
                }
                _ => return Err(HardcoverError::Json),
            }
        }
    }

    fn string(&mut self) -> Result<String, HardcoverError> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or(HardcoverError::Json)?;
            self.pos += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.peek().ok_or(HardcoverError::Json)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => self.unicode_escape(&mut out)?,
                        _ => return Err(HardcoverError::Json),
                    }
                }
                c if c < 0x20 => return Err(HardcoverError::Json),
                c if c < 0x80 => out.push(c as char),
                c => {
                    // Copy a complete UTF-8 sequence straight through.
                    let start = self.pos - 1;
                    let len = utf8_len(c);
                    let end = start + len;
                    if end > self.bytes.len() {
                        return Err(HardcoverError::Json);
                    }
                    let seq = core::str::from_utf8(&self.bytes[start..end])
                        .map_err(|_| HardcoverError::Json)?;
                    out.push_str(seq);
                    self.pos = end;
                }
            }
        }
    }

    fn unicode_escape(&mut self, out: &mut String) -> Result<(), HardcoverError> {
        let hi = self.hex4()?;
        let cp = if (0xD800..=0xDBFF).contains(&hi) {
            if self.peek() != Some(b'\\') || self.bytes.get(self.pos + 1) != Some(&b'u') {
                return Err(HardcoverError::Json);
            }
            self.pos += 2;
            let lo = self.hex4()?;
            if !(0xDC00..=0xDFFF).contains(&lo) {
                return Err(HardcoverError::Json);
            }
            0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
        } else if (0xDC00..=0xDFFF).contains(&hi) {
            return Err(HardcoverError::Json);
        } else {
            hi
        };
        out.push(char::from_u32(cp).ok_or(HardcoverError::Json)?);
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, HardcoverError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let c = self.peek().ok_or(HardcoverError::Json)?;
            self.pos += 1;
            let digit = (c as char).to_digit(16).ok_or(HardcoverError::Json)?;
            value = value * 16 + digit;
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<Json, HardcoverError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == digits_start {
            return Err(HardcoverError::Json);
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(HardcoverError::Json);
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(HardcoverError::Json);
            }
        }
        let text = core::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| HardcoverError::Json)?;
        let n: f64 = text.parse().map_err(|_| HardcoverError::Json)?;
        Ok(Json::Number(n))
    }
}

fn utf8_len(lead: u8) -> usize {
    match lead {
        0xF0..=0xF7 => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

// ----------------------------------------------------------- Request types

/// A GraphQL operation ready to be serialized as an HTTP JSON body.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphqlRequest {
    pub query: &'static str,
    pub variables: Json,
}

impl GraphqlRequest {
    /// Compact `{"query":…,"variables":…}` body.
    pub fn body(&self) -> String {
        let mut out = String::with_capacity(self.query.len() + 48);
        out.push_str("{\"query\":");
        write_json_string(self.query, &mut out);
        out.push_str(",\"variables\":");
        self.variables.write(&mut out);
        out.push('}');
        out
    }
}

/// Reading status mirrors Hardcover's default `reading_status` rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStatus {
    WantToRead,
    CurrentlyReading,
    Read,
    Paused,
    DidNotFinish,
}

impl ReadStatus {
    /// Hardcover `status_id`. Kept in one place so it is trivial to remap.
    pub fn hardcover_id(self) -> u8 {
        match self {
            ReadStatus::WantToRead => 1,
            ReadStatus::CurrentlyReading => 2,
            ReadStatus::Read => 3,
            ReadStatus::Paused => 4,
            ReadStatus::DidNotFinish => 5,
        }
    }

    pub fn from_id(id: u8) -> Option<ReadStatus> {
        match id {
            1 => Some(ReadStatus::WantToRead),
            2 => Some(ReadStatus::CurrentlyReading),
            3 => Some(ReadStatus::Read),
            4 => Some(ReadStatus::Paused),
            5 => Some(ReadStatus::DidNotFinish),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ReadStatus::WantToRead => "want_to_read",
            ReadStatus::CurrentlyReading => "currently_reading",
            ReadStatus::Read => "read",
            ReadStatus::Paused => "paused",
            ReadStatus::DidNotFinish => "did_not_finish",
        }
    }
}

/// One progress change for a book already resolved to a Hardcover id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressUpdate {
    pub book_id: u64,
    pub status: ReadStatus,
    /// Whole-percent progress, 0..=100.
    pub percent: u8,
}

impl ProgressUpdate {
    pub fn new(book_id: u64, status: ReadStatus, percent: u8) -> Self {
        Self { book_id, status, percent: percent.min(100) }
    }
}

/// Build the request that resolves a title/author to a Hardcover book id.
pub fn book_lookup_request(title: &str, author: &str) -> GraphqlRequest {
    let title = truncate_chars(title, MAX_LOOKUP_TITLE_BYTES);
    let author = truncate_chars(author, MAX_LOOKUP_AUTHOR_BYTES);
    let title_pattern = wildcard(title);
    let author_pattern = wildcard(author);
    GraphqlRequest {
        query: BOOK_LOOKUP_QUERY,
        variables: Json::Object(alloc::vec![
            (String::from("title"), Json::String(title_pattern)),
            (String::from("author"), Json::String(author_pattern)),
        ]),
    }
}

/// Build the request that writes status + progress for a known book id.
pub fn progress_request(update: &ProgressUpdate) -> GraphqlRequest {
    GraphqlRequest {
        query: PROGRESS_MUTATION,
        variables: Json::Object(alloc::vec![
            (String::from("userBookId"), Json::Number(update.book_id as f64)),
            (String::from("statusId"), Json::Number(update.status.hardcover_id() as f64)),
            (String::from("progress"), Json::Number(update.percent.min(100) as f64)),
        ]),
    }
}

fn wildcard(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('%');
    out.push_str(s);
    out.push('%');
    out
}

fn truncate_chars(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// -------------------------------------------------------- Response parsing

/// A book resolved from a lookup response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookHit {
    pub id: u64,
    pub title: String,
    pub author: String,
}

/// A book/status confirmed by a progress mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressAck {
    pub book_id: u64,
    pub status: ReadStatus,
    pub percent: u8,
}

/// Extract the first book from a lookup response, or `None` for no match.
pub fn parse_book_lookup(body: &str) -> Result<Option<BookHit>, HardcoverError> {
    let root = Json::parse(body)?;
    check_graphql_errors(&root)?;
    let books = root
        .get("data")
        .and_then(|d| d.get("books"))
        .and_then(Json::as_array)
        .ok_or(HardcoverError::Malformed)?;
    let Some(book) = books.first() else {
        return Ok(None);
    };
    let id = book.get("id").and_then(Json::as_u64).ok_or(HardcoverError::Malformed)?;
    let title = book.get("title").and_then(Json::as_str).unwrap_or("").into();
    let author = book.get("author_name").and_then(Json::as_str).unwrap_or("").into();
    Ok(Some(BookHit { id, title, author }))
}

/// Extract the acknowledged book/status/progress from a mutation response.
pub fn parse_progress_response(body: &str) -> Result<ProgressAck, HardcoverError> {
    let root = Json::parse(body)?;
    check_graphql_errors(&root)?;
    let row = root
        .get("data")
        .and_then(|d| d.get("update_user_book"))
        .ok_or(HardcoverError::Malformed)?;
    let book_id = row.get("id").and_then(Json::as_u64).ok_or(HardcoverError::Malformed)?;
    let status_id = row.get("status_id").and_then(Json::as_u64).ok_or(HardcoverError::Malformed)?;
    let status = ReadStatus::from_id(status_id as u8).ok_or(HardcoverError::BadField)?;
    let progress = row
        .get("progress")
        .and_then(Json::as_f64)
        .ok_or(HardcoverError::Malformed)?;
    if !progress.is_finite() {
        return Err(HardcoverError::Malformed);
    }
    // Round half-up without std's `f64::round`, then clamp to 0..=100.
    let percent = if progress <= 0.0 {
        0
    } else if progress >= 100.0 {
        100
    } else {
        (progress + 0.5) as u8
    };
    Ok(ProgressAck { book_id, status, percent })
}

fn check_graphql_errors(root: &Json) -> Result<(), HardcoverError> {
    if let Some(errors) = root.get("errors").and_then(Json::as_array) {
        if let Some(first) = errors.first() {
            let message =
                first.get("message").and_then(Json::as_str).unwrap_or("unknown GraphQL error");
            return Err(HardcoverError::Graphql(String::from(message)));
        }
    }
    Ok(())
}

// --------------------------------------------------------------- Transport

/// Anything that can POST a GraphQL body and return the response text.
///
/// Implemented for the firmware HTTP client; tests use an in-memory mock.
pub trait SyncTransport {
    fn execute(&mut self, request: &GraphqlRequest) -> Result<String, HardcoverError>;
}

// ------------------------------------------------------------- Offline queue

/// Bounded, deduplicated queue of pending progress updates.
///
/// Only the latest update per book is retained, so a reader who flips through
/// pages while offline stores one record per book rather than one per page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncQueue {
    ops: Vec<ProgressUpdate>,
}

impl SyncQueue {
    pub fn new() -> Self {
        Self { ops: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Pending updates, oldest first.
    pub fn pending(&self) -> &[ProgressUpdate] {
        &self.ops
    }

    /// Queue an update. Replaces any pending update for the same book; when
    /// the queue is full the oldest unrelated book is dropped.
    pub fn push(&mut self, update: ProgressUpdate) {
        if let Some(pos) = self.ops.iter().position(|o| o.book_id == update.book_id) {
            self.ops.remove(pos);
        }
        self.ops.push(update);
        if self.ops.len() > MAX_QUEUE_ENTRIES {
            self.ops.remove(0);
        }
    }

    pub fn clear(&mut self) {
        self.ops.clear();
    }

    /// Send every queued update, oldest first.
    ///
    /// On the first failure the offending update (and everything after it)
    /// stays queued and the error is returned, so a later flush can retry.
    pub fn flush<T: SyncTransport>(&mut self, transport: &mut T) -> Result<usize, HardcoverError> {
        let mut sent = 0;
        while let Some(op) = self.ops.first().copied() {
            let response = transport.execute(&progress_request(&op))?;
            let ack = parse_progress_response(&response)?;
            if ack.book_id != op.book_id {
                return Err(HardcoverError::Malformed);
            }
            self.ops.remove(0);
            sent += 1;
        }
        Ok(sent)
    }

    /// Record an update and, if a transport is supplied, attempt an immediate
    /// flush. Failure leaves the update queued.
    pub fn record<T: SyncTransport>(
        &mut self,
        update: ProgressUpdate,
        transport: Option<&mut T>,
    ) -> Result<usize, HardcoverError> {
        self.push(update);
        match transport {
            Some(t) => self.flush(t),
            None => Ok(0),
        }
    }

    /// Binary layout: `ver u8 | count u16 | [book_id u64 | status u8 | percent u8]*`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(3 + self.ops.len() * 10);
        out.push(SYNC_QUEUE_VERSION);
        out.extend_from_slice(&(self.ops.len() as u16).to_le_bytes());
        for op in &self.ops {
            out.extend_from_slice(&op.book_id.to_le_bytes());
            out.push(op.status.hardcover_id());
            out.push(op.percent.min(100));
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, HardcoverError> {
        let mut r = ByteReader { bytes };
        let version = r.u8()?;
        if version != SYNC_QUEUE_VERSION {
            return Err(HardcoverError::BadVersion(version));
        }
        let count = r.u16()? as usize;
        if count > MAX_QUEUE_ENTRIES {
            return Err(HardcoverError::BadField);
        }
        let mut ops = Vec::with_capacity(count);
        for _ in 0..count {
            let book_id = r.u64()?;
            let status = ReadStatus::from_id(r.u8()?).ok_or(HardcoverError::BadField)?;
            let percent = r.u8()?;
            if percent > 100 {
                return Err(HardcoverError::BadField);
            }
            ops.push(ProgressUpdate { book_id, status, percent });
        }
        if !r.bytes.is_empty() {
            return Err(HardcoverError::BadField);
        }
        Ok(Self { ops })
    }
}

struct ByteReader<'a> {
    bytes: &'a [u8],
}

impl<'a> ByteReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], HardcoverError> {
        if self.bytes.len() < n {
            return Err(HardcoverError::BadField);
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, HardcoverError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, HardcoverError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u64(&mut self) -> Result<u64, HardcoverError> {
        let b = self.take(8)?;
        let mut arr = [0u8; 8];
        arr.copy_from_slice(b);
        Ok(u64::from_le_bytes(arr))
    }
}

// ------------------------------------------------------- SD persistence

#[cfg(feature = "std")]
impl SyncQueue {
    /// Write the queue to `path` (`sync_queue.bin` on the SD card).
    pub fn save(&self, path: &std::path::Path) -> Result<(), HardcoverError> {
        std::fs::write(path, self.encode()).map_err(|_| HardcoverError::Io)
    }

    pub fn load(path: &std::path::Path) -> Result<Self, HardcoverError> {
        let bytes = std::fs::read(path).map_err(|_| HardcoverError::Io)?;
        Self::decode(&bytes)
    }

    /// Load, or an empty queue when the file is missing/corrupt.
    pub fn load_or_default(path: &std::path::Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    /// Save to `<dir>/sync_queue.bin`.
    pub fn save_in_dir(&self, dir: &std::path::Path) -> Result<(), HardcoverError> {
        self.save(&dir.join(SYNC_QUEUE_FILE))
    }

    /// Load `<dir>/sync_queue.bin`, falling back to an empty queue.
    pub fn load_from_dir(dir: &std::path::Path) -> Self {
        Self::load_or_default(&dir.join(SYNC_QUEUE_FILE))
    }
}

// ------------------------------------------------------------------- Tests

#[cfg(test)]
mod tests {
    use super::*;

    fn update(book_id: u64, status: ReadStatus, percent: u8) -> ProgressUpdate {
        ProgressUpdate { book_id, status, percent }
    }

    // ------------------------------------------------------ payload format

    #[test]
    fn book_lookup_body_is_a_graphql_json_request() {
        let body = book_lookup_request("The Hobbit", "Tolkien").body();
        assert!(body.starts_with("{\"query\":"));
        assert!(body.contains("\"variables\":{"));
        assert!(body.contains("\"title\":\"%The Hobbit%\""));
        assert!(body.contains("\"author\":\"%Tolkien%\""));
        // The document itself is carried as an escaped JSON string.
        assert!(body.contains("BookLookup"));
        assert!(body.contains("\\n"));
    }

    #[test]
    fn lookup_truncates_on_char_boundaries() {
        let long = "é".repeat(MAX_LOOKUP_TITLE_BYTES); // 2 bytes each
        let body = book_lookup_request(&long, "a").body();
        let parsed = Json::parse(&body).unwrap();
        let title = parsed.get("variables").unwrap().get("title").unwrap().as_str().unwrap();
        assert!(title.len() <= MAX_LOOKUP_TITLE_BYTES + 2);
        // Truncation must not split a multi-byte character.
        assert!(core::str::from_utf8(title.as_bytes()).is_ok());
    }

    #[test]
    fn progress_body_carries_status_and_percent() {
        let body = progress_request(&update(42, ReadStatus::CurrentlyReading, 17)).body();
        let parsed = Json::parse(&body).unwrap();
        let vars = parsed.get("variables").unwrap();
        assert_eq!(vars.get("userBookId").unwrap().as_u64(), Some(42));
        assert_eq!(vars.get("statusId").unwrap().as_u64(), Some(2));
        assert_eq!(vars.get("progress").unwrap().as_u64(), Some(17));
        assert!(parsed.get("query").unwrap().as_str().unwrap().contains("UpdateProgress"));
    }

    #[test]
    fn progress_percent_is_clamped() {
        let body = progress_request(&ProgressUpdate::new(1, ReadStatus::Read, 200)).body();
        let parsed = Json::parse(&body).unwrap();
        assert_eq!(parsed.get("variables").unwrap().get("progress").unwrap().as_u64(), Some(100));
    }

    #[test]
    fn json_writer_escapes_strings_and_integers() {
        let value = Json::Object(alloc::vec![
            (String::from("s"), Json::String(String::from("a\"b\\c\nd"))),
            (String::from("n"), Json::Number(7.0)),
            (String::from("f"), Json::Number(1.5)),
            (String::from("b"), Json::Bool(true)),
            (String::from("z"), Json::Null),
        ]);
        let mut out = String::new();
        value.write(&mut out);
        assert_eq!(out, "{\"s\":\"a\\\"b\\\\c\\nd\",\"n\":7,\"f\":1.5,\"b\":true,\"z\":null}");
        assert_eq!(Json::parse(&out).unwrap(), value);
    }

    // ------------------------------------------------------ response parse

    #[test]
    fn lookup_parses_first_book() {
        let body = r#"{"data":{"books":[{"id":314,"title":"Dune","author_name":"Herbert"}]}}"#;
        let hit = parse_book_lookup(body).unwrap().unwrap();
        assert_eq!(hit, BookHit { id: 314, title: "Dune".into(), author: "Herbert".into() });
    }

    #[test]
    fn lookup_empty_result_is_none() {
        assert_eq!(parse_book_lookup(r#"{"data":{"books":[]}}"#).unwrap(), None);
    }

    #[test]
    fn graphql_errors_are_surfaced() {
        let body = r#"{"errors":[{"message":"not authenticated"}]}"#;
        assert_eq!(
            parse_book_lookup(body),
            Err(HardcoverError::Graphql("not authenticated".into()))
        );
        assert_eq!(
            parse_progress_response(body),
            Err(HardcoverError::Graphql("not authenticated".into()))
        );
        // An empty errors array is not an error.
        assert_eq!(parse_book_lookup(r#"{"errors":[],"data":{"books":[]}}"#).unwrap(), None);
    }

    #[test]
    fn lookup_malformed_shapes_rejected() {
        assert_eq!(parse_book_lookup("{"), Err(HardcoverError::Json));
        assert_eq!(parse_book_lookup("{\"data\":{}}"), Err(HardcoverError::Malformed));
        assert_eq!(
            parse_book_lookup("{\"data\":{\"books\":[{\"title\":\"x\"}]}}"),
            Err(HardcoverError::Malformed)
        );
    }

    #[test]
    fn progress_response_parses_and_rounds() {
        let body = r#"{"data":{"update_user_book":{"id":9,"progress":12.6,"status_id":3}}}"#;
        let ack = parse_progress_response(body).unwrap();
        assert_eq!(ack, ProgressAck { book_id: 9, status: ReadStatus::Read, percent: 13 });
        assert_eq!(
            parse_progress_response(r#"{"data":{"update_user_book":{"id":9,"progress":0,"status_id":9}}}"#),
            Err(HardcoverError::BadField)
        );
        assert_eq!(parse_progress_response("null"), Err(HardcoverError::Malformed));
    }

    #[test]
    fn json_parser_handles_escapes_and_unicode() {
        let value = Json::parse(r#"{"k":"\u00e9\uD83D\uDE80\"\\","a":[1,-2,3.5,true,false,null]}"#)
            .unwrap();
        assert_eq!(value.get("k").unwrap().as_str(), Some("é🚀\"\\"));
        let arr = value.get("a").unwrap().as_array().unwrap();
        assert_eq!(arr.len(), 6);
        assert_eq!(arr[0].as_u64(), Some(1));
        assert_eq!(arr[1].as_u64(), None); // negative
        assert_eq!(arr[2].as_f64(), Some(3.5));
        assert_eq!(arr[3].as_bool(), Some(true));
        assert_eq!(arr[5], Json::Null);
        assert!(Json::parse("{} trailing").is_err());
        assert!(Json::parse(r#"{"a":"\q"}"#).is_err());
    }

    #[test]
    fn json_parser_rejects_deep_nesting() {
        let deep = "[".repeat(MAX_JSON_DEPTH + 1);
        assert_eq!(Json::parse(&deep), Err(HardcoverError::Json));
    }

    // ---------------------------------------------------- queue persistence

    #[test]
    fn queue_deduplicates_and_caps() {
        let mut q = SyncQueue::new();
        q.push(update(1, ReadStatus::WantToRead, 0));
        q.push(update(2, ReadStatus::CurrentlyReading, 5));
        q.push(update(1, ReadStatus::CurrentlyReading, 10));
        assert_eq!(q.len(), 2);
        assert_eq!(q.pending()[0].book_id, 2); // 1 moved to the back
        assert_eq!(q.pending()[1], update(1, ReadStatus::CurrentlyReading, 10));

        for id in 0..(MAX_QUEUE_ENTRIES as u64 + 5) {
            q.push(update(id, ReadStatus::Read, 100));
        }
        assert_eq!(q.len(), MAX_QUEUE_ENTRIES);
        assert_eq!(q.pending().last().unwrap().book_id, MAX_QUEUE_ENTRIES as u64 + 4);
    }

    #[test]
    fn queue_encode_decode_round_trip() {
        let mut q = SyncQueue::new();
        q.push(update(0, ReadStatus::WantToRead, 0));
        q.push(update(u64::MAX, ReadStatus::DidNotFinish, 100));
        let bytes = q.encode();
        assert_eq!(bytes[0], SYNC_QUEUE_VERSION);
        assert_eq!(SyncQueue::decode(&bytes).unwrap(), q);
        assert_eq!(SyncQueue::decode(&SyncQueue::new().encode()).unwrap(), SyncQueue::new());
    }

    #[test]
    fn queue_decode_rejects_corruption() {
        let good = SyncQueue::new().encode();
        assert_eq!(SyncQueue::decode(&[]), Err(HardcoverError::BadField));
        assert_eq!(SyncQueue::decode(&[SYNC_QUEUE_VERSION]), Err(HardcoverError::BadField));
        let mut bad = good.clone();
        bad[0] = 2;
        assert_eq!(SyncQueue::decode(&bad), Err(HardcoverError::BadVersion(2)));
        let mut bad = good.clone();
        bad[1..3].copy_from_slice(&(MAX_QUEUE_ENTRIES as u16 + 1).to_le_bytes());
        assert_eq!(SyncQueue::decode(&bad), Err(HardcoverError::BadField));

        let mut q = SyncQueue::new();
        q.push(update(1, ReadStatus::Read, 50));
        let mut bytes = q.encode();
        bytes.push(0);
        assert_eq!(SyncQueue::decode(&bytes), Err(HardcoverError::BadField));
        let mut bytes = q.encode();
        bytes[11] = 99; // invalid status id
        assert_eq!(SyncQueue::decode(&bytes), Err(HardcoverError::BadField));
        let mut bytes = q.encode();
        bytes[12] = 101; // percent out of range
        assert_eq!(SyncQueue::decode(&bytes), Err(HardcoverError::BadField));
    }

    #[cfg(feature = "std")]
    #[test]
    fn queue_persists_to_sync_queue_bin() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = SyncQueue::new();
        q.push(update(7, ReadStatus::CurrentlyReading, 42));
        q.push(update(8, ReadStatus::Read, 100));

        assert_eq!(SyncQueue::load_from_dir(dir.path()), SyncQueue::new());
        q.save_in_dir(dir.path()).unwrap();
        let path = dir.path().join(SYNC_QUEUE_FILE);
        assert!(path.exists());
        assert_eq!(SyncQueue::load_from_dir(dir.path()), q);

        // A corrupt file degrades to an empty queue rather than panicking.
        std::fs::write(&path, b"garbage").unwrap();
        assert_eq!(SyncQueue::load_from_dir(dir.path()), SyncQueue::new());
    }

    // ------------------------------------------------------------- flushing

    struct MockTransport {
        responses: Vec<Result<String, HardcoverError>>,
        sent: Vec<String>,
    }

    impl SyncTransport for MockTransport {
        fn execute(&mut self, request: &GraphqlRequest) -> Result<String, HardcoverError> {
            self.sent.push(request.body());
            self.responses.remove(0)
        }
    }

    fn ack(book_id: u64, status: ReadStatus, percent: u8) -> String {
        alloc::format!(
            "{{\"data\":{{\"update_user_book\":{{\"id\":{book_id},\"progress\":{percent},\"status_id\":{}}}}}}}",
            status.hardcover_id()
        )
    }

    #[test]
    fn flush_sends_oldest_first_and_clears() {
        let mut q = SyncQueue::new();
        q.push(update(1, ReadStatus::CurrentlyReading, 10));
        q.push(update(2, ReadStatus::Read, 100));
        let mut t = MockTransport {
            responses: alloc::vec![
                Ok(ack(1, ReadStatus::CurrentlyReading, 10)),
                Ok(ack(2, ReadStatus::Read, 100)),
            ],
            sent: alloc::vec![],
        };
        assert_eq!(q.flush(&mut t).unwrap(), 2);
        assert!(q.is_empty());
        assert_eq!(t.sent.len(), 2);
        // Precise body for the first queued update.
        assert!(t.sent[0].contains("\"userBookId\":1"));
        assert!(t.sent[0].contains("\"progress\":10"));
    }

    #[test]
    fn flush_retains_unsent_updates_on_failure() {
        let mut q = SyncQueue::new();
        q.push(update(1, ReadStatus::CurrentlyReading, 10));
        q.push(update(2, ReadStatus::Read, 100));
        let mut t = MockTransport {
            responses: alloc::vec![Ok(ack(1, ReadStatus::CurrentlyReading, 10)), Err(HardcoverError::Transport)],
            sent: alloc::vec![],
        };
        assert_eq!(q.flush(&mut t), Err(HardcoverError::Transport));
        assert_eq!(q.pending(), &[update(2, ReadStatus::Read, 100)]);

        // Retry succeeds and drains the rest.
        t.responses.push(Ok(ack(2, ReadStatus::Read, 100)));
        assert_eq!(q.flush(&mut t).unwrap(), 1);
        assert!(q.is_empty());
    }

    #[test]
    fn record_queues_offline_and_flushes_online() {
        let mut q = SyncQueue::new();
        assert_eq!(q.record(update(3, ReadStatus::WantToRead, 0), None::<&mut MockTransport>).unwrap(), 0);
        assert_eq!(q.len(), 1);

        let mut t = MockTransport {
            responses: alloc::vec![Ok(ack(3, ReadStatus::WantToRead, 0))],
            sent: alloc::vec![],
        };
        assert_eq!(q.record(update(3, ReadStatus::CurrentlyReading, 1), Some(&mut t)).unwrap(), 1);
        assert!(q.is_empty());
    }
}
