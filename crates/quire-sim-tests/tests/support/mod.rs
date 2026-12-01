//! Simulated X4 device over a `tempfile` SD card (VERIFICATION.md E2E-*).
//!
//! The firmware has no storage/net layer yet, so this module is the
//! executable spec of the contract those layers must implement, built only
//! from `quire-core`:
//!
//! ```text
//! <sd>/books/<name>.epub                    uploaded books
//! <sd>/books/.upload.part                   in-flight upload (deleted on error/boot)
//! <sd>/.quire/sync_queue.bin                Hardcover offline queue
//! <sd>/.quire/cache/<hash>/meta.bin         BookMeta
//! <sd>/.quire/cache/<hash>/cover.bin        CoverThumb (image or fallback)
//! <sd>/.quire/cache/<hash>/progress.bin     ReadingProgress (atomic replace)
//! <sd>/.quire/cache/<hash>/chNNNN.lay       LayoutHeader + page records
//! ```
//!
//! Rules: every cache record is validated on read; any decode error,
//! version mismatch, hash mismatch or layout-signature mismatch discards and
//! rebuilds that one artifact from the EPUB (progress resets to the start).
//! Nothing here may panic on SD contents.

#![allow(dead_code)]

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use quire_core::cache::{BookMeta, CoverThumb, ReadingProgress, MAX_AUTHOR_BYTES, MAX_TITLE_BYTES};
use quire_core::epub::{ByteRead, Epub, StdSource};
use quire_core::grid;
use quire_core::hardcover::{
    GraphqlRequest, HardcoverError, Json, ProgressUpdate, ReadStatus, SyncQueue, SyncTransport,
};
use quire_core::image_ops::{self, DitherMode};
use quire_core::layout::{LayoutConfig, LayoutHeader, Page, Paginator, HEADER_LEN};
use quire_core::transfer::{MpParser, TransferError, WriteSink};

pub mod common {
    #![allow(dead_code)]
    include!("../../../quire-core/tests/common/mod.rs");
}

pub const BOOKS_DIR: &str = "books";
pub const STATE_DIR: &str = ".quire";
pub const CACHE_DIR: &str = ".quire/cache";
pub const UPLOAD_PART: &str = ".upload.part";
/// SD read granularity used by the model.
pub const IO_CHUNK: usize = 4096;
/// Typical TCP payload per received segment.
pub const TCP_CHUNK: usize = 1460;
/// Refuse to buffer cover/inline images larger than this (bytes, encoded).
pub const MAX_IMAGE_ENTRY: u32 = 64 * 1024;
/// Upper bound on one encoded page record read back from SD.
pub const MAX_PAGE_RECORD: usize = 16 * 1024;

pub type Hash = [u8; 16];

pub fn hex(h: &Hash) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

/// Streaming content hash: two FNV-1a-64 lanes, read in `IO_CHUNK` pieces.
pub fn hash_file(path: &Path) -> io::Result<Hash> {
    let mut f = File::open(path)?;
    let (mut a, mut b) = (0xcbf2_9ce4_8422_2325u64, 0x8422_2325_cbf2_9ce4u64);
    let mut buf = [0u8; IO_CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &x in &buf[..n] {
            a = (a ^ x as u64).wrapping_mul(0x0100_0000_01b3);
            b = (b ^ x as u64).wrapping_mul(0x0000_0100_0000_01b3 ^ 0x10);
        }
    }
    let mut h = [0u8; 16];
    h[..8].copy_from_slice(&a.to_le_bytes());
    h[8..].copy_from_slice(&b.to_le_bytes());
    Ok(h)
}

fn truncate_utf8(s: &str, max: usize) -> String {
    let mut n = s.len().min(max);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    s[..n].to_string()
}

/// Write via temp file + rename so power loss leaves old or new, never torn.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

// ================================================================ Fixtures

/// Binary PGM (`P5`) - test stand-in for an image decoder, which quire-core
/// does not have yet (VERIFICATION.md finding F1).
pub fn pgm(w: usize, h: usize, seed: u8) -> Vec<u8> {
    let mut v = format!("P5\n{w} {h}\n255\n").into_bytes();
    for y in 0..h {
        for x in 0..w {
            v.push(((x * 255 / w.max(1)) as u8).wrapping_add(seed) ^ ((y * 7) as u8));
        }
    }
    v
}

pub fn decode_pgm(bytes: &[u8]) -> Option<(usize, usize, &[u8])> {
    let mut fields = Vec::new();
    let mut i = 0;
    while fields.len() < 4 {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let s = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if s == i {
            return None;
        }
        fields.push(std::str::from_utf8(&bytes[s..i]).ok()?);
    }
    i += 1; // single whitespace before raster
    if fields[0] != "P5" || fields[3] != "255" {
        return None;
    }
    let (w, h): (usize, usize) = (fields[1].parse().ok()?, fields[2].parse().ok()?);
    let px = bytes.get(i..i.checked_add(w.checked_mul(h)?)?)?;
    Some((w, h, px))
}

const CONTAINER: &str = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

/// A book with text, a decodable cover and an inline image, in 3 chapters
/// long enough to span several pages each. `seed` varies content (and hash).
pub fn rich_epub(title: &str, seed: u8) -> Vec<u8> {
    let opf = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{title}</dc:title><dc:creator>Verification Author</dc:creator>
    <meta name="cover" content="cov"/>
  </metadata>
  <manifest>
    <item id="cov" href="img/cover.pgm" media-type="image/x-portable-graymap"/>
    <item id="fig" href="img/figure.pgm" media-type="image/x-portable-graymap"/>
    <item id="c1" href="text/c1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="text/c2.xhtml" media-type="application/xhtml+xml"/>
    <item id="c3" href="text/c3.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c1"/><itemref idref="c2"/><itemref idref="c3"/></spine>
</package>"#
    );
    let chapter = |n: usize, image: bool| {
        let mut s = format!(
            "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><h1>Chapter {n}</h1>"
        );
        for p in 0..40 {
            s.push_str(&format!(
                "<p>Chapter {n} paragraph {p} (seed {seed}) carries enough filler words \
                 to wrap across several lines on the 480 pixel wide portrait page.</p>"
            ));
            if image && p == 6 {
                s.push_str(
                    "<p><img src=\"../img/figure.pgm\" alt=\"figure\" width=\"300\" height=\"200\"/></p>",
                );
            }
        }
        s.push_str("</body></html>");
        s
    };
    let cover = pgm(120, 180, seed);
    let figure = pgm(300, 200, seed.wrapping_add(1));
    let (c1, c2, c3) = (chapter(1, true), chapter(2, false), chapter(3, false));
    common::zip(&[
        ("mimetype", b"application/epub+zip", false),
        ("META-INF/container.xml", CONTAINER.as_bytes(), true),
        ("OEBPS/content.opf", opf.as_bytes(), true),
        ("OEBPS/text/c1.xhtml", c1.as_bytes(), true),
        ("OEBPS/text/c2.xhtml", c2.as_bytes(), true),
        ("OEBPS/text/c3.xhtml", c3.as_bytes(), true),
        ("OEBPS/img/cover.pgm", &cover, false),
        ("OEBPS/img/figure.pgm", &figure, true),
    ])
}

// ================================================================ Upload

/// Upload sink that streams to an SD file and records write granularity.
pub struct FileSink {
    file: File,
    pub bytes: u64,
    pub writes: u64,
}

impl FileSink {
    pub fn create(path: &Path) -> io::Result<Self> {
        Ok(Self { file: File::create(path)?, bytes: 0, writes: 0 })
    }
}

impl WriteSink for FileSink {
    fn write(&mut self, buf: &[u8]) -> Result<(), TransferError> {
        self.bytes += buf.len() as u64;
        self.writes += 1;
        self.file.write_all(buf).map_err(|_| TransferError::Sink)
    }
    fn close(&mut self) -> Result<(), TransferError> {
        self.file.flush().map_err(|_| TransferError::Sink)
    }
}

pub fn multipart_body(boundary: &str, filename: &str, body: &[u8]) -> Vec<u8> {
    let mut v = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
         Content-Type: application/epub+zip\r\n\r\n"
    )
    .into_bytes();
    v.extend_from_slice(body);
    v.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    v
}

/// Firmware contract for a sanitized on-SD filename: basename only, no
/// hidden/empty names, `.epub` suffix (case-insensitive).
pub fn sanitize_filename(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next()?.trim();
    let ok = base.len() > 5
        && !base.starts_with('.')
        && base.to_ascii_lowercase().ends_with(".epub")
        && !base.contains('\0');
    ok.then(|| base.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadError {
    Transfer(TransferError),
    BadName,
    Io,
}

pub struct UploadStats {
    pub path: PathBuf,
    pub bytes: u64,
    pub sink_writes: u64,
}

/// `POST /api/upload`: stream `chunks` through the multipart parser into
/// `books/.upload.part`, then rename. Any failure deletes the part file.
pub fn upload_stream<'a>(
    sd: &Path,
    boundary: &str,
    chunks: impl IntoIterator<Item = &'a [u8]>,
) -> Result<UploadStats, UploadError> {
    let books = sd.join(BOOKS_DIR);
    fs::create_dir_all(&books).map_err(|_| UploadError::Io)?;
    let part = books.join(UPLOAD_PART);
    let mut sink = FileSink::create(&part).map_err(|_| UploadError::Io)?;
    let outcome = (|| {
        let mut p = MpParser::new(boundary.as_bytes(), &mut sink);
        for c in chunks {
            p.feed(c).map_err(UploadError::Transfer)?;
        }
        p.finish().map_err(UploadError::Transfer)?;
        let name = p.filename().and_then(sanitize_filename).ok_or(UploadError::BadName)?;
        Ok(name)
    })();
    let (bytes, sink_writes) = (sink.bytes, sink.writes);
    drop(sink);
    match outcome {
        Ok(name) => {
            let dst = books.join(name);
            fs::rename(&part, &dst).map_err(|_| UploadError::Io)?;
            Ok(UploadStats { path: dst, bytes, sink_writes })
        }
        Err(e) => {
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

pub fn upload(sd: &Path, filename: &str, epub: &[u8]) -> Result<UploadStats, UploadError> {
    let body = multipart_body("QuireBoundary7MA4YWxk", filename, epub);
    upload_stream(sd, "QuireBoundary7MA4YWxk", body.chunks(TCP_CHUNK))
}

// ================================================================ Device

#[derive(Debug, Clone)]
pub struct LibraryEntry {
    pub hash: Hash,
    pub file: PathBuf,
    pub meta: BookMeta,
    pub cover_from_image: bool,
}

pub struct Device {
    pub sd: PathBuf,
    pub cfg: LayoutConfig,
    pub library: Vec<LibraryEntry>,
    /// Human-readable record of every rebuild/skip (asserted by tests).
    pub events: Vec<String>,
}

pub fn cache_dir(sd: &Path, h: &Hash) -> PathBuf {
    sd.join(CACHE_DIR).join(hex(h))
}

fn open_epub(path: &Path) -> Option<Epub<StdSource<File>>> {
    Epub::open(StdSource::new(File::open(path).ok()?).ok()?).ok()
}

/// Read a whole archive entry, refusing anything over `max` bytes.
fn read_entry(epub: &mut Epub<StdSource<File>>, path: &str, max: u32) -> Option<Vec<u8>> {
    if epub.entry_size(path).ok()? > max {
        return None;
    }
    let mut r = epub.open_entry(path).ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = r.read(&mut buf).ok()?;
        if n == 0 {
            return Some(out);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

impl Device {
    /// Power-on: no RAM state survives; everything is re-derived from SD.
    pub fn boot(sd: &Path, cfg: LayoutConfig) -> Device {
        let mut d = Device { sd: sd.to_path_buf(), cfg, library: Vec::new(), events: Vec::new() };
        let _ = fs::remove_file(sd.join(BOOKS_DIR).join(UPLOAD_PART));
        d.index();
        d
    }

    fn event(&mut self, s: String) {
        self.events.push(s);
    }

    /// Scan `books/`, (re)build per-book cache, drop orphaned cache dirs.
    pub fn index(&mut self) {
        let mut files: Vec<PathBuf> = fs::read_dir(self.sd.join(BOOKS_DIR))
            .map(|rd| {
                rd.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| {
                        p.extension().is_some_and(|e| e.eq_ignore_ascii_case("epub"))
                            && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        self.library.clear();
        for f in files {
            let Ok(hash) = hash_file(&f) else { continue };
            if self.library.iter().any(|e| e.hash == hash) {
                self.event(format!("skip duplicate {}", f.display()));
                continue;
            }
            match self.load_or_build(&f, hash) {
                Some(e) => self.library.push(e),
                None => self.event(format!("skip unreadable {}", f.display())),
            }
        }
        let live: Vec<String> = self.library.iter().map(|e| hex(&e.hash)).collect();
        if let Ok(rd) = fs::read_dir(self.sd.join(CACHE_DIR)) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !live.contains(&name) {
                    let p = e.path();
                    let _ = if p.is_dir() { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
                    self.event(format!("remove orphan cache {name}"));
                }
            }
        }
    }

    fn load_or_build(&mut self, file: &Path, hash: Hash) -> Option<LibraryEntry> {
        let cdir = cache_dir(&self.sd, &hash);
        if cdir.exists() && !cdir.is_dir() {
            let _ = fs::remove_file(&cdir);
            self.event(format!("cache path was a file {}", hex(&hash)));
        }
        fs::create_dir_all(&cdir).ok()?;

        let cached = fs::read(cdir.join("meta.bin"))
            .ok()
            .and_then(|b| BookMeta::decode(&b).ok())
            .filter(|m| m.hash == hash);
        let cover_ok = fs::read(cdir.join("cover.bin"))
            .ok()
            .is_some_and(|b| CoverThumb::decode(&b).is_ok());

        if let (Some(meta), true) = (&cached, cover_ok) {
            return Some(LibraryEntry {
                hash,
                file: file.to_path_buf(),
                meta: meta.clone(),
                cover_from_image: meta.has_cover,
            });
        }
        self.event(format!(
            "rebuild {} meta_ok={} cover_ok={cover_ok}",
            hex(&hash),
            cached.is_some()
        ));

        let mut epub = open_epub(file)?;
        let title = truncate_utf8(&epub.metadata.title, MAX_TITLE_BYTES);
        let author = truncate_utf8(&epub.metadata.author, MAX_AUTHOR_BYTES);
        let thumb = epub
            .metadata
            .cover
            .clone()
            .and_then(|p| read_entry(&mut epub, &p, MAX_IMAGE_ENTRY))
            .and_then(|bytes| {
                let (w, h, px) = decode_pgm(&bytes)?;
                let d = image_ops::scale_and_dither_cover(px, w, h, DitherMode::FloydSteinberg).ok()?;
                // Aspect-fit may be narrower than the slot: centre it.
                let mut t = CoverThumb::blank();
                let (ox, oy) = ((grid_cover_w() - d.width) / 2, (grid_cover_h() - d.height) / 2);
                for y in 0..d.height {
                    for x in 0..d.width {
                        t.set(ox + x, oy + y, d.get(x, y));
                    }
                }
                Some(t)
            });
        let from_image = thumb.is_some();
        let thumb = thumb.unwrap_or_else(|| grid::fallback_cover(&title, &author));
        let meta = BookMeta {
            hash,
            title,
            author,
            chapter_count: u16::try_from(epub.spine.len()).ok()?,
            has_cover: from_image,
        };
        atomic_write(&cdir.join("cover.bin"), &thumb.encode()).ok()?;
        atomic_write(&cdir.join("meta.bin"), &meta.encode().ok()?).ok()?;
        Some(LibraryEntry { hash, file: file.to_path_buf(), meta, cover_from_image: from_image })
    }

    pub fn cover(&self, h: &Hash) -> Option<CoverThumb> {
        CoverThumb::decode(&fs::read(cache_dir(&self.sd, h).join("cover.bin")).ok()?).ok()
    }

    /// Entries on grid page `page` (clamped like the UI does).
    pub fn grid_page(&self, page: usize) -> &[LibraryEntry] {
        &self.library[grid::page_range(self.library.len(), grid::clamp_page(self.library.len(), page))]
    }

    /// `POST /api/books/delete {hash}`: remove book + cache, then re-index.
    pub fn delete(&mut self, h: &Hash) -> bool {
        let Some(e) = self.library.iter().find(|e| &e.hash == h).cloned() else { return false };
        let ok = fs::remove_file(&e.file).is_ok();
        let _ = fs::remove_dir_all(cache_dir(&self.sd, h));
        self.index();
        ok
    }

    pub fn open(&mut self, h: &Hash) -> Option<Reader> {
        let e = self.library.iter().find(|e| &e.hash == h)?.clone();
        let mut r = Reader {
            epub: open_epub(&e.file)?,
            cdir: cache_dir(&self.sd, h),
            cfg: self.cfg,
            chapters: e.meta.chapter_count,
            chapter: 0,
            page: 0,
            offsets: Vec::new(),
            current: Page::default(),
            events: Vec::new(),
            layout_builds: 0,
        };
        let saved = fs::read(r.cdir.join("progress.bin"))
            .ok()
            .map(|b| ReadingProgress::decode(&b));
        let p = match saved {
            Some(Ok(p)) if p.chapter < r.chapters => p,
            Some(_) => {
                r.events.push("progress invalid -> start".into());
                ReadingProgress::default()
            }
            None => ReadingProgress::default(),
        };
        r.seek(p.chapter, |pages| {
            // Same layout: trust the page index if it still starts at offset.
            if pages.get(p.page as usize).is_some_and(|pg| pg.start_offset == p.offset) {
                return p.page;
            }
            // Re-laid-out: last page starting at or before the saved offset.
            pages.iter().rposition(|pg| pg.start_offset <= p.offset).unwrap_or(0) as u16
        })?;
        self.events.append(&mut r.events);
        Some(r)
    }

    /// Hardcover sync step (Wi-Fi up): flush the queue, persist the rest.
    pub fn sync<T: SyncTransport>(&self, t: &mut T) -> Result<usize, HardcoverError> {
        let dir = self.sd.join(STATE_DIR);
        let mut q = SyncQueue::load_from_dir(&dir);
        let r = q.flush(t);
        q.save_in_dir(&dir)?;
        r
    }

    pub fn queue(&self) -> SyncQueue {
        SyncQueue::load_from_dir(&self.sd.join(STATE_DIR))
    }
}

fn grid_cover_w() -> usize {
    quire_core::cache::COVER_W
}
fn grid_cover_h() -> usize {
    quire_core::cache::COVER_H
}

// ================================================================ Reader

pub struct Reader {
    epub: Epub<StdSource<File>>,
    cdir: PathBuf,
    cfg: LayoutConfig,
    pub chapters: u16,
    pub chapter: u16,
    pub page: u16,
    /// File offsets of page records in the current chapter's layout file.
    offsets: Vec<u64>,
    pub current: Page,
    pub events: Vec<String>,
    pub layout_builds: u32,
}

impl Reader {
    fn layout_path(&self, ch: u16) -> PathBuf {
        self.cdir.join(format!("ch{ch:04}.lay"))
    }

    /// Validate the cached layout for `ch` and return its record offsets.
    fn load_layout(&self, ch: u16, sig: u32) -> Option<Vec<u64>> {
        let bytes = fs::read(self.layout_path(ch)).ok()?;
        let hdr = LayoutHeader::decode(&bytes).ok()?;
        if hdr.signature != sig {
            return None;
        }
        let (mut offs, mut at) = (Vec::with_capacity(hdr.page_count as usize), HEADER_LEN);
        while at < bytes.len() {
            let (_, used) = Page::decode_record(&bytes[at..]).ok()?;
            offs.push(at as u64);
            at += used;
        }
        (offs.len() == hdr.page_count as usize && !offs.is_empty()).then_some(offs)
    }

    fn build_layout(&mut self, ch: u16) -> Option<Vec<u64>> {
        self.layout_builds += 1;
        let mut pager = Paginator::new(self.cfg).ok()?;
        let path = self.layout_path(ch);
        let tmp = path.with_extension("tmp");
        let mut f = File::create(&tmp).ok()?;
        f.write_all(&[0u8; HEADER_LEN]).ok()?;
        let (mut offs, mut at, mut err) = (Vec::new(), HEADER_LEN as u64, false);
        let mut chap = self.epub.chapter(ch as usize).ok()?;
        let n = pager
            .paginate(&mut chap, &mut |p: Page| match p.encode_record() {
                Ok(rec) if f.write_all(&rec).is_ok() => {
                    offs.push(at);
                    at += rec.len() as u64;
                }
                _ => err = true,
            })
            .ok()?;
        if err || n == 0 {
            return None;
        }
        let hdr = LayoutHeader { signature: pager.signature(), page_count: n };
        f.seek(SeekFrom::Start(0)).ok()?;
        f.write_all(&hdr.encode()).ok()?;
        drop(f);
        fs::rename(&tmp, &path).ok()?;
        Some(offs)
    }

    fn read_page(&self, ch: u16, at: u64) -> Option<Page> {
        let mut f = File::open(self.layout_path(ch)).ok()?;
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut len = [0u8; 4];
        f.read_exact(&mut len).ok()?;
        let len = u32::from_le_bytes(len) as usize;
        // Never trust an on-SD length for an allocation size.
        if len > MAX_PAGE_RECORD {
            return None;
        }
        let mut rec = vec![0u8; 4 + len];
        rec[..4].copy_from_slice(&(len as u32).to_le_bytes());
        f.read_exact(&mut rec[4..]).ok()?;
        Page::decode_record(&rec).ok().map(|(p, _)| p)
    }

    /// Load chapter `ch` (cached or rebuilt) and go to the page `pick` picks.
    fn seek(&mut self, ch: u16, pick: impl FnOnce(&[Page]) -> u16) -> Option<()> {
        let sig = Paginator::new(self.cfg).ok()?.signature();
        let offs = match self.load_layout(ch, sig) {
            Some(o) => o,
            None => {
                self.events.push(format!("rebuild layout ch={ch}"));
                self.build_layout(ch)?
            }
        };
        // Page-start offsets only (picker needs them); content read lazily.
        let starts: Vec<Page> = offs
            .iter()
            .map(|&o| self.read_page(ch, o).map(|p| Page { start_offset: p.start_offset, items: vec![] }))
            .collect::<Option<_>>()?;
        let page = pick(&starts).min(offs.len() as u16 - 1);
        self.current = self.read_page(ch, offs[page as usize])?;
        self.offsets = offs;
        self.chapter = ch;
        self.page = page;
        Some(())
    }

    pub fn page_count(&self) -> u16 {
        self.offsets.len() as u16
    }

    /// Forward one page (crossing chapters). Persists progress. `false` at end.
    pub fn next(&mut self) -> bool {
        let moved = if self.page + 1 < self.page_count() {
            self.page += 1;
            self.current = self.read_page(self.chapter, self.offsets[self.page as usize]).unwrap_or_default();
            true
        } else if self.chapter + 1 < self.chapters {
            self.seek(self.chapter + 1, |_| 0).is_some()
        } else {
            false
        };
        if moved {
            self.save_progress();
        }
        moved
    }

    /// Back one page (crossing chapters to the previous chapter's last page).
    pub fn prev(&mut self) -> bool {
        let moved = if self.page > 0 {
            self.page -= 1;
            self.current = self.read_page(self.chapter, self.offsets[self.page as usize]).unwrap_or_default();
            true
        } else if self.chapter > 0 {
            self.seek(self.chapter - 1, |p| p.len() as u16 - 1).is_some()
        } else {
            false
        };
        if moved {
            self.save_progress();
        }
        moved
    }

    pub fn progress(&self) -> ReadingProgress {
        ReadingProgress {
            chapter: self.chapter,
            page: self.page,
            offset: self.current.start_offset,
            dirty_sync: true,
        }
    }

    fn save_progress(&self) {
        let _ = atomic_write(&self.cdir.join("progress.bin"), &self.progress().encode());
    }

    /// Whole-book percent, chapter-granular plus position within chapter.
    pub fn percent(&self) -> u8 {
        let within = (self.page as u32 + 1) * 100 / self.page_count().max(1) as u32;
        ((self.chapter as u32 * 100 + within) / self.chapters.max(1) as u32).min(100) as u8
    }

    /// Close the book: queue (never send) a Hardcover update. Offline-safe.
    pub fn close(self, sd: &Path, hardcover_id: Option<u64>) {
        if let Some(id) = hardcover_id {
            let dir = sd.join(STATE_DIR);
            let mut q = SyncQueue::load_from_dir(&dir);
            let pct = self.percent();
            let status = if pct >= 100 { ReadStatus::Read } else { ReadStatus::CurrentlyReading };
            q.push(ProgressUpdate::new(id, status, pct));
            let _ = q.save_in_dir(&dir);
        }
    }

    pub fn epub(&mut self) -> &mut Epub<StdSource<File>> {
        &mut self.epub
    }
}

/// Read an inline image entry with the same bound the renderer would use.
pub fn read_image(epub: &mut Epub<StdSource<File>>, path: &str) -> Option<Vec<u8>> {
    read_entry(epub, path, MAX_IMAGE_ENTRY)
}

// ================================================================ Hardcover

/// In-memory Hardcover endpoint. Echoes mutations like the real API.
#[derive(Default)]
pub struct MockHardcover {
    pub online: bool,
    pub calls: usize,
    /// Fail (transport error) on this 1-based call number.
    pub fail_on_call: Option<usize>,
    /// `(book_id, status_id, percent)` per accepted mutation.
    pub accepted: Vec<(u64, u8, u8)>,
}

impl SyncTransport for MockHardcover {
    fn execute(&mut self, req: &GraphqlRequest) -> Result<String, HardcoverError> {
        self.calls += 1;
        if !self.online || self.fail_on_call == Some(self.calls) {
            return Err(HardcoverError::Transport);
        }
        let body = Json::parse(&req.body())?;
        let v = body.get("variables").ok_or(HardcoverError::Malformed)?;
        let num = |k: &str| v.get(k).and_then(Json::as_u64).ok_or(HardcoverError::Malformed);
        let (id, status, pct) = (num("userBookId")?, num("statusId")? as u8, num("progress")? as u8);
        self.accepted.push((id, status, pct));
        Ok(format!(
            r#"{{"data":{{"update_user_book":{{"id":{id},"progress":{pct},"status_id":{status}}}}}}}"#
        ))
    }
}
