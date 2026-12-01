//! Streaming EPUB reader: ZIP central directory, bounded-memory DEFLATE,
//! a tiny XML pull parser, OPF metadata/spine and XHTML chapter tokens.
//!
//! Nothing here loads a whole archive or a whole entry: the archive is read
//! through [`Source::read_at`], entries are inflated through a 32 KiB window,
//! and XML is parsed from a 256-byte lookahead buffer.
//!
//! Limitations (by design): no ZIP64, no encryption, UTF-8 content only,
//! no CSS. Entry CRCs are not verified.

use alloc::boxed::Box;
use alloc::rc::Rc;
use core::cell::RefCell;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use miniz_oxide::inflate::core::inflate_flags::TINFL_FLAG_HAS_MORE_INPUT;
use miniz_oxide::inflate::core::{decompress, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;

pub const MAX_SPINE: usize = u16::MAX as usize;
const WINDOW: usize = 32 * 1024;
const IN_BUF: usize = 512;
const XML_BUF: usize = 256;
const MAX_NAME: usize = 64;
const MAX_ATTR: usize = 512;
const TEXT_CHUNK: usize = 200;
const MAX_META: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpubError {
    /// The underlying source failed or returned too little data.
    Io,
    NotZip,
    Unsupported(&'static str),
    Corrupt(&'static str),
    /// A required archive entry or OPF element is missing.
    Missing(&'static str),
    /// Spine index out of range.
    BadIndex,
}

// ------------------------------------------------------------------ Source

/// Random-access byte source (SD file, in-memory slice, ...).
pub trait Source {
    fn len(&self) -> u64;
    /// Read up to `buf.len()` bytes at `offset`; returns bytes read (0 at EOF).
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, EpubError>;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read_exact_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> Result<(), EpubError> {
        while !buf.is_empty() {
            let n = self.read_at(offset, buf)?;
            if n == 0 {
                return Err(EpubError::Io);
            }
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }
}

impl<T: Source + ?Sized> Source for &mut T {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, EpubError> {
        (**self).read_at(offset, buf)
    }
}

/// A cloneable handle to one source, for streams that outlive a borrow.
pub struct Shared<S>(Rc<RefCell<S>>);

impl<S: Source> Shared<S> {
    pub fn new(source: S) -> Self {
        Self(Rc::new(RefCell::new(source)))
    }
}

impl<S> Clone for Shared<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<S: Source> Source for Shared<S> {
    fn len(&self) -> u64 {
        self.0.borrow().len()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, EpubError> {
        self.0.borrow_mut().read_at(offset, buf)
    }
}

/// In-memory source.
#[derive(Clone, Copy)]
pub struct SliceSource<'a>(pub &'a [u8]);

impl Source for SliceSource<'_> {
    fn len(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, EpubError> {
        let Ok(off) = usize::try_from(offset) else { return Ok(0) };
        if off >= self.0.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.0.len() - off);
        buf[..n].copy_from_slice(&self.0[off..off + n]);
        Ok(n)
    }
}

/// Adapter for any `std::io::Read + Seek` (e.g. `std::fs::File`).
#[cfg(feature = "std")]
pub struct StdSource<T> {
    inner: T,
    len: u64,
}

#[cfg(feature = "std")]
impl<T: std::io::Read + std::io::Seek> StdSource<T> {
    pub fn new(mut inner: T) -> Result<Self, EpubError> {
        let len = inner.seek(std::io::SeekFrom::End(0)).map_err(|_| EpubError::Io)?;
        Ok(Self { inner, len })
    }
}

#[cfg(feature = "std")]
impl<T: std::io::Read + std::io::Seek> Source for StdSource<T> {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, EpubError> {
        self.inner.seek(std::io::SeekFrom::Start(offset)).map_err(|_| EpubError::Io)?;
        self.inner.read(buf).map_err(|_| EpubError::Io)
    }
}

/// Sequential byte stream consumed by the XML parser.
pub trait ByteRead {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, EpubError>;
}

impl ByteRead for &[u8] {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, EpubError> {
        let n = buf.len().min(self.len());
        buf[..n].copy_from_slice(&self[..n]);
        *self = &self[n..];
        Ok(n)
    }
}

// --------------------------------------------------------------------- ZIP

const SIG_EOCD: u32 = 0x0605_4b50;
const SIG_CEN: u32 = 0x0201_4b50;
const SIG_LOC: u32 = 0x0403_4b50;

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipEntry {
    pub method: u16,
    pub comp_size: u32,
    pub uncomp_size: u32,
    local_offset: u32,
}

/// Central-directory location. The directory itself is scanned entry by entry
/// on demand, never loaded whole.
#[derive(Debug, Clone, Copy)]
pub struct ZipArchive {
    cd_offset: u64,
    cd_count: u16,
}

impl ZipArchive {
    pub fn open<S: Source>(src: &mut S) -> Result<Self, EpubError> {
        let len = src.len();
        if len < 22 {
            return Err(EpubError::NotZip);
        }
        let mut buf = [0u8; 512];
        let limit = len.saturating_sub(22 + 65_535);
        let mut end = len;
        loop {
            let start = end.saturating_sub(buf.len() as u64);
            let chunk = &mut buf[..(end - start) as usize];
            src.read_exact_at(start, chunk)?;
            if chunk.len() >= 22 {
                for i in (0..=chunk.len() - 22).rev() {
                    if u32le(chunk, i) == SIG_EOCD {
                        let e = &chunk[i..];
                        let (disk, cd_disk) = (u16le(e, 4), u16le(e, 6));
                        let count = u16le(e, 10);
                        let (cd_size, cd_off) = (u32le(e, 12), u32le(e, 16));
                        if disk != 0 || cd_disk != 0 {
                            return Err(EpubError::Unsupported("multi-disk zip"));
                        }
                        if count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_off == 0xFFFF_FFFF {
                            return Err(EpubError::Unsupported("zip64"));
                        }
                        if cd_off as u64 + cd_size as u64 > len {
                            return Err(EpubError::Corrupt("central directory range"));
                        }
                        return Ok(Self { cd_offset: cd_off as u64, cd_count: count });
                    }
                }
            }
            if start <= limit || start == 0 {
                return Err(EpubError::NotZip);
            }
            end = start + 21; // overlap so a signature can't straddle chunks
        }
    }

    /// Find an entry by exact name.
    pub fn find<S: Source>(&self, src: &mut S, name: &str) -> Result<Option<ZipEntry>, EpubError> {
        let want = name.as_bytes();
        let mut off = self.cd_offset;
        let mut hdr = [0u8; 46];
        let mut nbuf = [0u8; 256];
        for _ in 0..self.cd_count {
            src.read_exact_at(off, &mut hdr)?;
            if u32le(&hdr, 0) != SIG_CEN {
                return Err(EpubError::Corrupt("central directory entry"));
            }
            let (nl, el, cl) =
                (u16le(&hdr, 28) as usize, u16le(&hdr, 30) as usize, u16le(&hdr, 32) as usize);
            let matches = nl == want.len() && nl <= nbuf.len() && {
                src.read_exact_at(off + 46, &mut nbuf[..nl])?;
                &nbuf[..nl] == want
            };
            if matches {
                if u16le(&hdr, 8) & 1 != 0 {
                    return Err(EpubError::Unsupported("encrypted entry"));
                }
                let (comp, uncomp, lho) = (u32le(&hdr, 20), u32le(&hdr, 24), u32le(&hdr, 42));
                if comp == 0xFFFF_FFFF || uncomp == 0xFFFF_FFFF || lho == 0xFFFF_FFFF {
                    return Err(EpubError::Unsupported("zip64"));
                }
                return Ok(Some(ZipEntry {
                    method: u16le(&hdr, 10),
                    comp_size: comp,
                    uncomp_size: uncomp,
                    local_offset: lho,
                }));
            }
            off += (46 + nl + el + cl) as u64;
        }
        Ok(None)
    }
}

struct Inflater {
    state: Box<DecompressorOxide>,
    window: Vec<u8>,
    out_pos: usize,
    pend: (usize, usize),
    input: [u8; IN_BUF],
    in_pos: usize,
    in_len: usize,
    done: bool,
}

/// Streaming reader over one archive entry (stored or deflated). `S` is
/// usually `&mut` the archive's source, or an owned handle to it.
pub struct EntryReader<S: Source> {
    src: S,
    /// Next compressed byte offset in the archive.
    pos: u64,
    /// Compressed bytes not yet pulled from the source.
    comp_left: u64,
    /// Stored: bytes left to deliver.
    infl: Option<Box<Inflater>>,
}

impl<S: Source> EntryReader<S> {
    pub fn new(mut src: S, e: &ZipEntry) -> Result<Self, EpubError> {
        let mut h = [0u8; 30];
        src.read_exact_at(e.local_offset as u64, &mut h)?;
        if u32le(&h, 0) != SIG_LOC {
            return Err(EpubError::Corrupt("local header"));
        }
        let data = e.local_offset as u64 + 30 + u16le(&h, 26) as u64 + u16le(&h, 28) as u64;
        if data + e.comp_size as u64 > src.len() {
            return Err(EpubError::Corrupt("entry range"));
        }
        let infl = match e.method {
            0 => None,
            8 => Some(Box::new(Inflater {
                state: Box::new(DecompressorOxide::new()),
                window: vec![0u8; WINDOW],
                out_pos: 0,
                pend: (0, 0),
                input: [0; IN_BUF],
                in_pos: 0,
                in_len: 0,
                done: false,
            })),
            _ => return Err(EpubError::Unsupported("compression method")),
        };
        Ok(Self { src, pos: data, comp_left: e.comp_size as u64, infl })
    }
}

impl<S: Source> ByteRead for EntryReader<S> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, EpubError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Some(f) = self.infl.as_deref_mut() else {
            let n = (buf.len() as u64).min(self.comp_left) as usize;
            if n == 0 {
                return Ok(0);
            }
            self.src.read_exact_at(self.pos, &mut buf[..n])?;
            self.pos += n as u64;
            self.comp_left -= n as u64;
            return Ok(n);
        };
        loop {
            let (s, e) = f.pend;
            if s < e {
                let n = buf.len().min(e - s);
                buf[..n].copy_from_slice(&f.window[s..s + n]);
                f.pend.0 += n;
                return Ok(n);
            }
            if f.done {
                return Ok(0);
            }
            if f.in_pos == f.in_len && self.comp_left > 0 {
                let n = (IN_BUF as u64).min(self.comp_left) as usize;
                self.src.read_exact_at(self.pos, &mut f.input[..n])?;
                self.pos += n as u64;
                self.comp_left -= n as u64;
                f.in_pos = 0;
                f.in_len = n;
            }
            let flags = if self.comp_left > 0 { TINFL_FLAG_HAS_MORE_INPUT } else { 0 };
            let (status, ic, oc) = decompress(
                &mut f.state,
                &f.input[f.in_pos..f.in_len],
                &mut f.window,
                f.out_pos,
                flags,
            );
            f.in_pos += ic;
            f.pend = (f.out_pos, f.out_pos + oc);
            f.out_pos = (f.out_pos + oc) & (WINDOW - 1);
            match status {
                TINFLStatus::Done => f.done = true,
                TINFLStatus::HasMoreOutput => {}
                TINFLStatus::NeedsMoreInput => {
                    if self.comp_left == 0 && f.in_pos == f.in_len && oc == 0 {
                        return Err(EpubError::Corrupt("truncated deflate stream"));
                    }
                }
                _ => return Err(EpubError::Corrupt("deflate stream")),
            }
        }
    }
}

// --------------------------------------------------------------------- XML

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XmlEvent {
    Start { name: String, attrs: Vec<(String, String)>, empty: bool },
    End { name: String },
    /// Entity-decoded text; long runs arrive as several events.
    Text(String),
}

impl XmlEvent {
    fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
        attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

/// Minimal pull parser. Element/attribute names are lower-cased with their
/// namespace prefix stripped (`dc:Title` -> `title`).
pub struct XmlReader<R: ByteRead> {
    r: R,
    buf: [u8; XML_BUF],
    pos: usize,
    len: usize,
    eof: bool,
    in_cdata: bool,
    pending_end: Option<String>,
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

fn named_entity(n: &[u8]) -> Option<char> {
    Some(match n {
        b"amp" => '&',
        b"lt" => '<',
        b"gt" => '>',
        b"quot" => '"',
        b"apos" => '\'',
        b"nbsp" => '\u{a0}',
        b"mdash" => '\u{2014}',
        b"ndash" => '\u{2013}',
        b"hellip" => '\u{2026}',
        b"lsquo" => '\u{2018}',
        b"rsquo" => '\u{2019}',
        b"ldquo" => '\u{201c}',
        b"rdquo" => '\u{201d}',
        b"copy" => '\u{a9}',
        _ => return None,
    })
}

impl<R: ByteRead> XmlReader<R> {
    pub fn new(r: R) -> Self {
        Self {
            r,
            buf: [0; XML_BUF],
            pos: 0,
            len: 0,
            eof: false,
            in_cdata: false,
            pending_end: None,
        }
    }

    /// Ensure at least `n` (<= XML_BUF) bytes are buffered unless EOF.
    fn fill(&mut self, n: usize) -> Result<usize, EpubError> {
        if self.len - self.pos < n && !self.eof {
            self.buf.copy_within(self.pos..self.len, 0);
            self.len -= self.pos;
            self.pos = 0;
            while self.len < n {
                let got = self.r.read(&mut self.buf[self.len..])?;
                if got == 0 {
                    self.eof = true;
                    break;
                }
                self.len += got;
            }
        }
        Ok(self.len - self.pos)
    }

    fn peek(&mut self) -> Result<Option<u8>, EpubError> {
        Ok(if self.fill(1)? > 0 { Some(self.buf[self.pos]) } else { None })
    }

    fn bump(&mut self) {
        self.pos += 1;
    }

    fn starts_with(&mut self, pat: &[u8]) -> Result<bool, EpubError> {
        Ok(self.fill(pat.len())? >= pat.len() && &self.buf[self.pos..self.pos + pat.len()] == pat)
    }

    /// Skip input up to and including `pat` (or to EOF).
    fn skip_past(&mut self, pat: &[u8]) -> Result<(), EpubError> {
        loop {
            if self.starts_with(pat)? {
                self.pos += pat.len();
                return Ok(());
            }
            if self.peek()?.is_none() {
                return Ok(());
            }
            self.bump();
        }
    }

    fn skip_ws(&mut self) -> Result<(), EpubError> {
        while let Some(b) = self.peek()? {
            if !is_ws(b) {
                break;
            }
            self.bump();
        }
        Ok(())
    }

    fn read_name(&mut self) -> Result<String, EpubError> {
        let mut v = Vec::new();
        while let Some(b) = self.peek()? {
            if is_ws(b) || matches!(b, b'/' | b'>' | b'=') {
                break;
            }
            if v.len() < MAX_NAME {
                v.push(b);
            }
            self.bump();
        }
        let s = String::from_utf8_lossy(&v);
        let local = s.rsplit(':').next().unwrap_or("");
        Ok(local.to_ascii_lowercase())
    }

    /// Called with the cursor on `&`. Appends the decoded char (or a literal `&`).
    fn entity(&mut self, out: &mut Vec<u8>) -> Result<(), EpubError> {
        let avail = self.fill(12)?;
        let window = &self.buf[self.pos + 1..self.pos + avail];
        let semi = window.iter().take(10).position(|&b| b == b';');
        let decoded = semi.and_then(|n| {
            let body = &window[..n];
            let c = if let Some(num) = body.strip_prefix(b"#") {
                let (digits, radix) = match num.strip_prefix(b"x").or_else(|| num.strip_prefix(b"X")) {
                    Some(h) => (h, 16),
                    None => (num, 10),
                };
                let s = core::str::from_utf8(digits).ok()?;
                char::from_u32(u32::from_str_radix(s, radix).ok()?)
            } else {
                named_entity(body)
            };
            c.map(|c| (c, n))
        });
        match decoded {
            Some((c, n)) => {
                let mut tmp = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
                self.pos += n + 2; // '&' + body + ';'
            }
            None => match semi {
                // Unknown but well-formed entity: drop it.
                Some(n) => self.pos += n + 2,
                None => {
                    out.push(b'&');
                    self.bump();
                }
            },
        }
        Ok(())
    }

    fn read_attr_value(&mut self) -> Result<String, EpubError> {
        let q = match self.peek()? {
            Some(q @ (b'"' | b'\'')) => q,
            _ => return Err(EpubError::Corrupt("xml attribute quote")),
        };
        self.bump();
        let mut v = Vec::new();
        loop {
            match self.peek()? {
                None => return Err(EpubError::Corrupt("xml eof in attribute")),
                Some(b) if b == q => {
                    self.bump();
                    break;
                }
                Some(b'&') => {
                    let mut tmp = Vec::new();
                    self.entity(&mut tmp)?;
                    if v.len() + tmp.len() <= MAX_ATTR {
                        v.extend_from_slice(&tmp);
                    }
                }
                Some(b) => {
                    if v.len() < MAX_ATTR {
                        v.push(b);
                    }
                    self.bump();
                }
            }
        }
        Ok(String::from_utf8_lossy(&v).into_owned())
    }

    fn read_text(&mut self, cdata: bool) -> Result<Option<XmlEvent>, EpubError> {
        let mut v = Vec::new();
        loop {
            if v.len() >= TEXT_CHUNK {
                if let Some(b) = self.peek()? {
                    if b & 0xC0 != 0x80 {
                        break; // chunk boundary on a char boundary
                    }
                }
            }
            if cdata {
                if self.starts_with(b"]]>")? {
                    self.pos += 3;
                    self.in_cdata = false;
                    break;
                }
            } else if self.peek()? == Some(b'<') {
                break;
            }
            match self.peek()? {
                None => {
                    self.in_cdata = false;
                    break;
                }
                Some(b'&') if !cdata => self.entity(&mut v)?,
                Some(b) => {
                    v.push(b);
                    self.bump();
                }
            }
        }
        if v.is_empty() {
            return Ok(None);
        }
        Ok(Some(XmlEvent::Text(String::from_utf8_lossy(&v).into_owned())))
    }

    fn read_tag(&mut self) -> Result<Option<XmlEvent>, EpubError> {
        // Cursor is just after '<'.
        if self.starts_with(b"/")? {
            self.bump();
            let name = self.read_name()?;
            self.skip_past(b">")?;
            return Ok(Some(XmlEvent::End { name }));
        }
        if self.starts_with(b"!--")? {
            self.skip_past(b"-->")?;
            return Ok(None);
        }
        if self.starts_with(b"![CDATA[")? {
            self.pos += 8;
            self.in_cdata = true;
            return Ok(None);
        }
        if self.starts_with(b"!")? {
            // DOCTYPE and friends; honour one level of [...] internal subset.
            let mut depth = 0i32;
            while let Some(b) = self.peek()? {
                self.bump();
                match b {
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    b'>' if depth <= 0 => break,
                    _ => {}
                }
            }
            return Ok(None);
        }
        if self.starts_with(b"?")? {
            self.skip_past(b"?>")?;
            return Ok(None);
        }
        let name = self.read_name()?;
        if name.is_empty() {
            return Err(EpubError::Corrupt("xml empty tag name"));
        }
        let mut attrs = Vec::new();
        let mut empty = false;
        loop {
            self.skip_ws()?;
            match self.peek()? {
                None => return Err(EpubError::Corrupt("xml eof in tag")),
                Some(b'>') => {
                    self.bump();
                    break;
                }
                Some(b'/') => {
                    self.bump();
                    empty = true;
                }
                Some(_) => {
                    let key = self.read_name()?;
                    self.skip_ws()?;
                    let value = if self.peek()? == Some(b'=') {
                        self.bump();
                        self.skip_ws()?;
                        self.read_attr_value()?
                    } else {
                        String::new()
                    };
                    if attrs.len() < 32 {
                        attrs.push((key, value));
                    }
                }
            }
        }
        if empty {
            self.pending_end = Some(name.clone());
        }
        Ok(Some(XmlEvent::Start { name, attrs, empty }))
    }

    /// Next event, or `None` at end of input. Empty elements (`<a/>`) yield a
    /// `Start { empty: true }` followed by the matching `End`.
    pub fn next_event(&mut self) -> Result<Option<XmlEvent>, EpubError> {
        loop {
            if let Some(name) = self.pending_end.take() {
                return Ok(Some(XmlEvent::End { name }));
            }
            if self.in_cdata {
                if let Some(ev) = self.read_text(true)? {
                    return Ok(Some(ev));
                }
                continue;
            }
            match self.peek()? {
                None => return Ok(None),
                Some(b'<') => {
                    self.bump();
                    if let Some(ev) = self.read_tag()? {
                        return Ok(Some(ev));
                    }
                }
                Some(_) => {
                    if let Some(ev) = self.read_text(false)? {
                        return Ok(Some(ev));
                    }
                }
            }
        }
    }
}

// -------------------------------------------------------------- Path utils

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolve `href` (may contain `#frag`, `?query`, `%20`, `..`) against the
/// directory `base_dir` (no trailing slash; empty for archive root).
pub fn resolve_path(base_dir: &str, href: &str) -> String {
    let href = href.split(['#', '?']).next().unwrap_or("");
    let href = percent_decode(href);
    let mut parts: Vec<&str> = Vec::new();
    let joined: String;
    let full: &str = if href.starts_with('/') {
        &href[1..]
    } else {
        joined = if base_dir.is_empty() {
            href.clone()
        } else {
            let mut s = String::from(base_dir);
            s.push('/');
            s.push_str(&href);
            s
        };
        &joined
    };
    for seg in full.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn dir_of(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

// --------------------------------------------------------------------- EPUB

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Metadata {
    pub title: String,
    pub author: String,
    /// Archive path of the cover image, if declared.
    pub cover: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpineItem {
    /// Archive path of the XHTML document.
    pub path: String,
}

fn truncate_utf8(s: &mut String, max: usize) {
    if s.len() > max {
        let mut n = max;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
}

pub struct Epub<S: Source> {
    src: S,
    zip: ZipArchive,
    opf_path: String,
    pub metadata: Metadata,
    pub spine: Vec<SpineItem>,
}

impl<S: Source> Epub<S> {
    pub fn open(mut src: S) -> Result<Self, EpubError> {
        let zip = ZipArchive::open(&mut src)?;
        let opf_path = {
            let e = zip
                .find(&mut src, "META-INF/container.xml")?
                .ok_or(EpubError::Missing("META-INF/container.xml"))?;
            let mut xml = XmlReader::new(EntryReader::new(&mut src, &e)?);
            let mut found = None;
            while let Some(ev) = xml.next_event()? {
                if let XmlEvent::Start { name, attrs, .. } = ev {
                    if name == "rootfile" {
                        if let Some(p) = XmlEvent::attr(&attrs, "full-path") {
                            found = Some(resolve_path("", p));
                            break;
                        }
                    }
                }
            }
            found.ok_or(EpubError::Missing("rootfile"))?
        };
        let mut epub = Self {
            src,
            zip,
            opf_path,
            metadata: Metadata::default(),
            spine: Vec::new(),
        };
        epub.parse_opf()?;
        Ok(epub)
    }

    pub fn opf_path(&self) -> &str {
        &self.opf_path
    }

    fn parse_opf(&mut self) -> Result<(), EpubError> {
        let base = String::from(dir_of(&self.opf_path));
        let e = self
            .zip
            .find(&mut self.src, &self.opf_path)?
            .ok_or(EpubError::Missing("opf"))?;
        let mut xml = XmlReader::new(EntryReader::new(&mut self.src, &e)?);

        let mut idrefs: Vec<String> = Vec::new();
        let mut cover_id: Option<String> = None;
        let mut cover_by_property: Option<String> = None;
        let mut title = String::new();
        let mut author = String::new();
        // Which metadata text we are inside: 1 = title, 2 = creator.
        let mut capture = 0u8;
        let mut in_metadata = false;

        while let Some(ev) = xml.next_event()? {
            match ev {
                XmlEvent::Start { name, attrs, .. } => match name.as_str() {
                    "metadata" => in_metadata = true,
                    "title" if in_metadata && title.is_empty() => capture = 1,
                    "creator" if in_metadata && author.is_empty() => capture = 2,
                    "meta" if in_metadata => {
                        if XmlEvent::attr(&attrs, "name") == Some("cover") {
                            cover_id = XmlEvent::attr(&attrs, "content").map(String::from);
                        }
                    }
                    "item" => {
                        let is_cover = XmlEvent::attr(&attrs, "properties")
                            .is_some_and(|p| p.split_ascii_whitespace().any(|p| p == "cover-image"));
                        if is_cover && cover_by_property.is_none() {
                            cover_by_property =
                                XmlEvent::attr(&attrs, "href").map(|h| resolve_path(&base, h));
                        }
                    }
                    "itemref" => {
                        if idrefs.len() >= MAX_SPINE {
                            return Err(EpubError::Unsupported("spine too large"));
                        }
                        if XmlEvent::attr(&attrs, "linear") != Some("no") {
                            if let Some(r) = XmlEvent::attr(&attrs, "idref") {
                                idrefs.push(String::from(r));
                            }
                        }
                    }
                    _ => {}
                },
                XmlEvent::Text(t) => match capture {
                    1 => title.push_str(&t),
                    2 => author.push_str(&t),
                    _ => {}
                },
                XmlEvent::End { name } => match name.as_str() {
                    "title" | "creator" => capture = 0,
                    "metadata" => in_metadata = false,
                    _ => {}
                },
            }
        }
        drop(xml);

        let mut title = String::from(title.trim());
        let mut author = String::from(author.trim());
        truncate_utf8(&mut title, MAX_META);
        truncate_utf8(&mut author, MAX_META);

        if idrefs.is_empty() {
            return Err(EpubError::Missing("spine"));
        }
        // Second pass: resolve only the ids that are needed. A manifest can
        // list thousands of images and fonts, far too many to keep in RAM.
        let mut paths: Vec<Option<String>> = Vec::new();
        paths.resize_with(idrefs.len(), || None);
        let mut cover_by_id: Option<String> = None;
        let mut xml = XmlReader::new(EntryReader::new(&mut self.src, &e)?);
        while let Some(ev) = xml.next_event()? {
            let XmlEvent::Start { name, attrs, .. } = ev else {
                continue;
            };
            if name != "item" {
                continue;
            }
            let id = XmlEvent::attr(&attrs, "id").unwrap_or("");
            let href = XmlEvent::attr(&attrs, "href").unwrap_or("");
            if cover_by_id.is_none() && cover_id.as_deref() == Some(id) {
                cover_by_id = Some(resolve_path(&base, href));
            }
            // The first manifest item with an id wins.
            for (r, path) in idrefs.iter().zip(&mut paths) {
                if path.is_none() && r == id {
                    *path = Some(resolve_path(&base, href));
                }
            }
        }
        drop(xml);
        drop(idrefs);

        self.spine = paths
            .into_iter()
            .flatten()
            .map(|path| SpineItem { path })
            .collect();
        if self.spine.is_empty() {
            return Err(EpubError::Missing("spine items"));
        }
        let cover = cover_by_id.or(cover_by_property);
        self.metadata = Metadata { title, author, cover };
        Ok(())
    }

    /// Open an archive entry by path for streaming.
    pub fn open_entry(&mut self, path: &str) -> Result<EntryReader<&mut S>, EpubError> {
        let e = self.zip.find(&mut self.src, path)?.ok_or(EpubError::Missing("entry"))?;
        EntryReader::new(&mut self.src, &e)
    }

    /// Whether reading an entry needs a decompressor (about 44 KB of heap).
    pub fn is_deflated(&mut self, path: &str) -> Result<bool, EpubError> {
        let e = self.zip.find(&mut self.src, path)?.ok_or(EpubError::Missing("entry"))?;
        Ok(e.method != 0)
    }

    /// Uncompressed size of an entry (e.g. to bound image decoding).
    pub fn entry_size(&mut self, path: &str) -> Result<u32, EpubError> {
        let e = self.zip.find(&mut self.src, path)?.ok_or(EpubError::Missing("entry"))?;
        Ok(e.uncomp_size)
    }

    /// Token stream for spine item `index`.
    pub fn chapter(&mut self, index: usize) -> Result<ChapterParser<EntryReader<&mut S>>, EpubError> {
        let path = self.spine.get(index).ok_or(EpubError::BadIndex)?.path.clone();
        let base = String::from(dir_of(&path));
        let rd = self.open_entry(&path)?;
        Ok(ChapterParser::new(rd, base))
    }
}

impl<S: Source + Clone> Epub<S> {
    /// Like [`Epub::chapter`], but the stream owns its own handle to the
    /// source, so it can be kept and resumed later.
    pub fn chapter_stream(
        &mut self,
        index: usize,
    ) -> Result<ChapterParser<EntryReader<S>>, EpubError> {
        let path = &self.spine.get(index).ok_or(EpubError::BadIndex)?.path;
        let entry = self
            .zip
            .find(&mut self.src, path)?
            .ok_or(EpubError::Missing("entry"))?;
        let base = String::from(dir_of(path));
        let reader = EntryReader::new(self.src.clone(), &entry)?;
        Ok(ChapterParser::new(reader, base))
    }
}

// ------------------------------------------------------------ Chapter tokens

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    /// Archive path (already resolved against the chapter).
    pub path: String,
    pub alt: String,
    pub width: Option<u16>,
    pub height: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// Inline text; whitespace is not yet collapsed.
    Text(String),
    /// Block boundary (start or end of p/div/h1/li/...).
    Para,
    LineBreak,
    /// Heading style on/off.
    Heading(bool),
    Image(ImageRef),
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li" | "ul" | "ol" | "blockquote"
            | "section" | "article" | "tr" | "table" | "pre" | "hr" | "header" | "footer"
            | "aside" | "figure" | "figcaption" | "dd" | "dt" | "dl" | "body"
    )
}

fn is_heading(name: &str) -> bool {
    matches!(name.as_bytes(), [b'h', b'1'..=b'6'])
}

fn parse_dim(s: Option<&str>) -> Option<u16> {
    let s = s?.trim().trim_end_matches("px");
    s.parse::<u16>().ok().filter(|&n| n > 0)
}

/// Turns XHTML into layout tokens. Skips `head`, `script`, `style`.
pub struct ChapterParser<R: ByteRead> {
    xml: XmlReader<R>,
    base: String,
    skip: u32,
    pending: Option<Token>,
}

impl<R: ByteRead> ChapterParser<R> {
    pub fn new(r: R, base_dir: String) -> Self {
        Self { xml: XmlReader::new(r), base: base_dir, skip: 0, pending: None }
    }

    pub fn next_token(&mut self) -> Result<Option<Token>, EpubError> {
        if let Some(t) = self.pending.take() {
            return Ok(Some(t));
        }
        while let Some(ev) = self.xml.next_event()? {
            match ev {
                XmlEvent::Text(t) => {
                    if self.skip == 0 && !t.is_empty() {
                        return Ok(Some(Token::Text(t)));
                    }
                }
                XmlEvent::Start { name, attrs, empty } => {
                    if self.skip > 0 {
                        if !empty {
                            self.skip += 1;
                        }
                        continue;
                    }
                    match name.as_str() {
                        "head" | "script" | "style" => {
                            if !empty {
                                self.skip = 1;
                            }
                        }
                        "br" => return Ok(Some(Token::LineBreak)),
                        "img" | "image" => {
                            let src = XmlEvent::attr(&attrs, "src")
                                .or_else(|| XmlEvent::attr(&attrs, "href"));
                            if let Some(src) = src {
                                return Ok(Some(Token::Image(ImageRef {
                                    path: resolve_path(&self.base, src),
                                    alt: String::from(XmlEvent::attr(&attrs, "alt").unwrap_or("")),
                                    width: parse_dim(XmlEvent::attr(&attrs, "width")),
                                    height: parse_dim(XmlEvent::attr(&attrs, "height")),
                                })));
                            }
                        }
                        n if is_block(n) => {
                            if is_heading(n) {
                                self.pending = Some(Token::Heading(true));
                            }
                            return Ok(Some(Token::Para));
                        }
                        _ => {}
                    }
                }
                XmlEvent::End { name } => {
                    if self.skip > 0 {
                        self.skip -= 1;
                        continue;
                    }
                    if is_block(&name) {
                        if is_heading(&name) {
                            self.pending = Some(Token::Para);
                            return Ok(Some(Token::Heading(false)));
                        }
                        return Ok(Some(Token::Para));
                    }
                }
            }
        }
        Ok(None)
    }
}

impl<R: ByteRead> Iterator for ChapterParser<R> {
    type Item = Result<Token, EpubError>;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_token().transpose()
    }
}

// -------------------------------------------------------------------- Tests

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;

    pub const PNG_BYTES: [u8; 12] = [0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6, 7, 8];

    /// Build a ZIP in memory. `(name, data, deflate)`.
    pub fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data, deflate) in entries {
            let comp = if *deflate {
                miniz_oxide::deflate::compress_to_vec(data, 6)
            } else {
                data.to_vec()
            };
            let method: u16 = if *deflate { 8 } else { 0 };
            let lho = out.len() as u32;
            out.extend_from_slice(&SIG_LOC.to_le_bytes());
            out.extend_from_slice(&[20, 0, 0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 4]); // time/date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc (unchecked)
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&comp);

            cd.extend_from_slice(&SIG_CEN.to_le_bytes());
            cd.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&[0; 4]);
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0; 12]); // extra, comment, disk, int attr, ext attr
            cd.extend_from_slice(&lho.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&SIG_EOCD.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    pub const CONTAINER: &str = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

    pub const OPF: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
    <dc:title>Tom &amp; Jerry: A Tale</dc:title>
    <dc:creator opf:role="aut">Jane Doe</dc:creator>
    <meta name="cover" content="cover-img"/>
  </metadata>
  <manifest>
    <item id="cover-img" href="images/cover%20art.png" media-type="image/png"/>
    <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="text/ch2.xhtml" media-type="application/xhtml+xml"/>
    <item id="c3" href="text/ch3.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="c2"/>
    <itemref idref="c1"/>
    <itemref idref="c3" linear="no"/>
  </spine>
</package>"#;

    pub const CH1: &str = r#"<?xml version="1.0"?>
<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.1//EN" "http://www.w3.org/TR/xhtml11/DTD/xhtml11.dtd">
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>Skip me</title><style>p { color: red }</style></head>
<body>
<h1>Chapter&nbsp;One</h1>
<p>It was a <i>dark</i> &amp; stormy night&#8230; <!-- hidden -->Caf&#xe9;.<br/>Next line.</p>
<p><img src="../images/pic.png" alt="A picture" width="200" height="100"/></p>
<p><![CDATA[a < b]]></p>
</body></html>"#;

    /// Large text chapter to force several inflate-window refills.
    pub fn big_chapter() -> String {
        let mut s = String::from("<html><body>");
        for i in 0..4000 {
            s.push_str(&alloc::format!("<p>Paragraph number {i} with filler text to grow.</p>\n"));
        }
        s.push_str("</body></html>");
        s
    }

    pub fn epub_bytes() -> Vec<u8> {
        let big = big_chapter();
        zip(&[
            ("mimetype", b"application/epub+zip", false),
            ("META-INF/container.xml", CONTAINER.as_bytes(), true),
            ("OEBPS/content.opf", OPF.as_bytes(), true),
            ("OEBPS/text/ch1.xhtml", CH1.as_bytes(), false),
            ("OEBPS/text/ch2.xhtml", big.as_bytes(), true),
            ("OEBPS/text/ch3.xhtml", b"<html><body><p>Hidden</p></body></html>", false),
            ("OEBPS/images/pic.png", &PNG_BYTES, true),
            ("OEBPS/images/cover art.png", &PNG_BYTES, false),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::*;
    use super::*;

    fn read_all<R: ByteRead>(r: &mut R) -> Vec<u8> {
        let mut out = Vec::new();
        let mut b = [0u8; 97]; // odd size on purpose
        loop {
            let n = r.read(&mut b).unwrap();
            if n == 0 {
                return out;
            }
            out.extend_from_slice(&b[..n]);
        }
    }

    #[test]
    fn zip_find_and_read_stored_and_deflated() {
        let bytes = epub_bytes();
        let mut src = SliceSource(&bytes);
        let zip = ZipArchive::open(&mut src).unwrap();
        assert!(zip.find(&mut src, "nope").unwrap().is_none());
        let e = zip.find(&mut src, "mimetype").unwrap().unwrap();
        assert_eq!(e.method, 0);
        assert_eq!(read_all(&mut EntryReader::new(&mut src, &e).unwrap()), b"application/epub+zip");
        let e = zip.find(&mut src, "OEBPS/images/pic.png").unwrap().unwrap();
        assert_eq!(e.method, 8);
        assert_eq!(read_all(&mut EntryReader::new(&mut src, &e).unwrap()), PNG_BYTES);
    }

    #[test]
    fn deflate_streams_larger_than_window() {
        let bytes = epub_bytes();
        let big = big_chapter();
        assert!(big.len() > 3 * WINDOW);
        let mut src = SliceSource(&bytes);
        let zip = ZipArchive::open(&mut src).unwrap();
        let e = zip.find(&mut src, "OEBPS/text/ch2.xhtml").unwrap().unwrap();
        assert_eq!(e.uncomp_size as usize, big.len());
        let got = read_all(&mut EntryReader::new(&mut src, &e).unwrap());
        assert_eq!(got, big.as_bytes());
    }

    #[test]
    fn zip_rejects_garbage_and_truncation() {
        let mut junk = SliceSource(&[0u8; 100]);
        assert_eq!(ZipArchive::open(&mut junk).unwrap_err(), EpubError::NotZip);
        let mut tiny = SliceSource(b"PK");
        assert_eq!(ZipArchive::open(&mut tiny).unwrap_err(), EpubError::NotZip);

        let bytes = epub_bytes();
        let mut src = SliceSource(&bytes[..bytes.len() / 2]);
        assert!(ZipArchive::open(&mut src).is_err());
    }

    #[test]
    fn eocd_found_with_trailing_comment_window() {
        // Append a 300-byte comment after EOCD: the scan must walk back.
        let mut bytes = epub_bytes();
        let n = bytes.len();
        bytes[n - 2..].copy_from_slice(&300u16.to_le_bytes());
        bytes.extend_from_slice(&[b'x'; 300]);
        let mut src = SliceSource(&bytes);
        assert!(ZipArchive::open(&mut src).is_ok());
    }

    #[test]
    fn xml_events_entities_and_skips() {
        let mut x = XmlReader::new(
            &b"<?xml version='1.0'?><!DOCTYPE a [<!ENTITY x 'y'>]><a:B k=\"1&amp;2\" z='q'>t&lt;&unknown;&#65;&#x42;<c/><![CDATA[<raw>]]></a:B>"[..],
        );
        let mut evs = Vec::new();
        while let Some(e) = x.next_event().unwrap() {
            evs.push(e);
        }
        use XmlEvent::*;
        assert_eq!(
            evs,
            alloc::vec![
                Start {
                    name: "b".into(),
                    attrs: alloc::vec![("k".into(), "1&2".into()), ("z".into(), "q".into())],
                    empty: false
                },
                Text("t<AB".into()),
                Start { name: "c".into(), attrs: Vec::new(), empty: true },
                End { name: "c".into() },
                Text("<raw>".into()),
                End { name: "b".into() },
            ]
        );
    }

    #[test]
    fn xml_long_text_is_chunked_on_char_boundaries() {
        let text = "é".repeat(500);
        let doc = alloc::format!("<a>{text}</a>");
        let mut x = XmlReader::new(doc.as_bytes());
        let mut joined = String::new();
        let mut chunks = 0;
        while let Some(e) = x.next_event().unwrap() {
            if let XmlEvent::Text(t) = e {
                chunks += 1;
                joined.push_str(&t);
            }
        }
        assert!(chunks > 1);
        assert_eq!(joined, text);
    }

    #[test]
    fn xml_errors() {
        let mut x = XmlReader::new(&b"<a href=\"unterminated"[..]);
        assert!(x.next_event().is_err());
        let mut x = XmlReader::new(&b"<a"[..]);
        assert!(x.next_event().is_err());
    }

    #[test]
    fn resolve_paths() {
        assert_eq!(resolve_path("OEBPS/text", "../images/a%20b.png#x"), "OEBPS/images/a b.png");
        assert_eq!(resolve_path("", "./a/b.xhtml?q"), "a/b.xhtml");
        assert_eq!(resolve_path("x", "/abs/y"), "abs/y");
        assert_eq!(resolve_path("a", "../../../b"), "b");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    #[test]
    fn open_parses_metadata_cover_and_spine() {
        let bytes = epub_bytes();
        let epub = Epub::open(SliceSource(&bytes)).unwrap();
        assert_eq!(epub.opf_path(), "OEBPS/content.opf");
        assert_eq!(epub.metadata.title, "Tom & Jerry: A Tale");
        assert_eq!(epub.metadata.author, "Jane Doe");
        assert_eq!(epub.metadata.cover.as_deref(), Some("OEBPS/images/cover art.png"));
        // linear="no" item excluded; order follows spine, not manifest.
        let paths: Vec<_> = epub.spine.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(paths, ["OEBPS/text/ch2.xhtml", "OEBPS/text/ch1.xhtml"]);
    }

    #[test]
    fn open_errors() {
        let no_container = zip(&[("a", b"x", false)]);
        assert_eq!(
            Epub::open(SliceSource(&no_container)).err(),
            Some(EpubError::Missing("META-INF/container.xml"))
        );
        let no_spine = zip(&[
            ("META-INF/container.xml", CONTAINER.as_bytes(), false),
            ("OEBPS/content.opf", b"<package><metadata/><manifest/><spine/></package>", false),
        ]);
        assert_eq!(Epub::open(SliceSource(&no_spine)).err(), Some(EpubError::Missing("spine")));
        let no_opf = zip(&[("META-INF/container.xml", CONTAINER.as_bytes(), false)]);
        assert_eq!(Epub::open(SliceSource(&no_opf)).err(), Some(EpubError::Missing("opf")));
    }

    #[test]
    fn cover_via_properties_fallback() {
        let opf = r#"<package><metadata><dc:title>T</dc:title></metadata><manifest>
            <item id="i" href="c.jpg" media-type="image/jpeg" properties="cover-image"/>
            <item id="a" href="a.xhtml" media-type="application/xhtml+xml"/></manifest>
            <spine><itemref idref="a"/></spine></package>"#;
        let bytes = zip(&[
            ("META-INF/container.xml", CONTAINER.as_bytes(), false),
            ("OEBPS/content.opf", opf.as_bytes(), false),
        ]);
        let epub = Epub::open(SliceSource(&bytes)).unwrap();
        assert_eq!(epub.metadata.cover.as_deref(), Some("OEBPS/c.jpg"));
        assert_eq!(epub.metadata.author, "");
    }

    #[test]
    fn chapter_tokens() {
        let bytes = epub_bytes();
        let mut epub = Epub::open(SliceSource(&bytes)).unwrap();
        let toks: Vec<Token> = epub.chapter(1).unwrap().map(|t| t.unwrap()).collect();
        let text: String = toks
            .iter()
            .filter_map(|t| if let Token::Text(s) = t { Some(s.as_str()) } else { None })
            .collect();
        assert!(!text.contains("Skip me") && !text.contains("color"));
        assert!(text.contains("Chapter\u{a0}One"));
        assert!(text.contains("dark & stormy night\u{2026} Café."));
        assert!(text.contains("a < b"));
        assert!(toks.contains(&Token::Heading(true)) && toks.contains(&Token::Heading(false)));
        assert!(toks.contains(&Token::LineBreak));
        let img = toks
            .iter()
            .find_map(|t| if let Token::Image(i) = t { Some(i.clone()) } else { None })
            .unwrap();
        assert_eq!(
            img,
            ImageRef {
                path: "OEBPS/images/pic.png".into(),
                alt: "A picture".into(),
                width: Some(200),
                height: Some(100)
            }
        );
        assert_eq!(epub.chapter(9).err(), Some(EpubError::BadIndex));
    }

    #[test]
    fn image_bytes_stream_from_resolved_path() {
        let bytes = epub_bytes();
        let mut epub = Epub::open(SliceSource(&bytes)).unwrap();
        let p = epub.metadata.cover.clone().unwrap();
        assert_eq!(epub.entry_size(&p).unwrap() as usize, PNG_BYTES.len());
        assert_eq!(read_all(&mut epub.open_entry("OEBPS/images/pic.png").unwrap()), PNG_BYTES);
        assert_eq!(epub.open_entry("missing").err(), Some(EpubError::Missing("entry")));
    }

    #[test]
    fn corrupt_deflate_is_an_error() {
        let mut bytes = zip(&[("f", b"hello hello hello hello hello", true)]);
        // Corrupt the compressed payload (right after 30-byte header + 1-byte name).
        bytes[31] = 0xFF;
        bytes[32] = 0xFF;
        let mut src = SliceSource(&bytes);
        let z = ZipArchive::open(&mut src).unwrap();
        let e = z.find(&mut src, "f").unwrap().unwrap();
        let mut r = EntryReader::new(&mut src, &e).unwrap();
        let mut b = [0u8; 64];
        let mut res = Ok(1);
        while let Ok(n) = res {
            if n == 0 {
                break;
            }
            res = r.read(&mut b);
        }
        assert!(res.is_err());
    }
}
