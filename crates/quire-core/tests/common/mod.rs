// Shared test helpers for quire-core integration tests.
//
// Provides in-memory EPUB generators (complete ZIP byte buffers) so tests
// never touch the real filesystem for parsing.

use std::vec::Vec;

// ------------------------------------------------------------------- ZIP

const SIG_LOC: u32 = 0x0403_4b50;
const SIG_CEN: u32 = 0x0201_4b50;
const SIG_EOCD: u32 = 0x0605_4b50;

/// Build an in-memory, minimal ZIP archive.  `(name, data, deflate)` entries.
/// Deflated entries use miniz_oxide raw deflate (zlib‑less, as EPUB expects).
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

        // local file header
        out.extend_from_slice(&SIG_LOC.to_le_bytes());
        out.extend_from_slice(&[20, 0, 0, 0]);          // version needed
        out.extend_from_slice(&method.to_le_bytes());    // compression method
        out.extend_from_slice(&[0; 4]);                  // time/date
        out.extend_from_slice(&0u32.to_le_bytes());      // crc-32 (none)
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes()); // compressed size
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // uncompressed size
        out.extend_from_slice(&(name.len() as u16).to_le_bytes()); // name len
        out.extend_from_slice(&0u16.to_le_bytes());      // extra len
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&comp);

        // central directory entry
        cd.extend_from_slice(&SIG_CEN.to_le_bytes());
        cd.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&[0; 4]);
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&[0; 12]); // extra, comment, disk, int/ext attrs
        cd.extend_from_slice(&lho.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }
    // end of central directory
    let cd_off = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&SIG_EOCD.to_le_bytes());
    out.extend_from_slice(&[0; 4]); // disk no
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes()); // disk entries
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes()); // total entries
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());      // cd size
    out.extend_from_slice(&cd_off.to_le_bytes());                 // cd offset
    out.extend_from_slice(&0u16.to_le_bytes());                   // comment len
    out
}

// ---------------------------------------------------------------- Fixtures

const PNG: [u8; 12] = [0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6, 7, 8];

const CONTAINER: &str = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

/// Return a minimal valid EPUB (ZIP bytes) containing:
/// - title "Test Book", author "A. N. Author"
/// - a declared cover image (`OEBPS/Images/cover.png`)
/// - two XHTML spine chapters (the first with a heading, paragraphs, and an
///   inline `<img>`; the second with several long paragraphs for pagination)
/// - a third chapter excluded from the spine (`linear="no"`).
pub fn minimal_epub() -> Vec<u8> {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
    <dc:title>Test Book</dc:title>
    <dc:creator opf:role="aut">A. N. Author</dc:creator>
    <meta name="cover" content="cover-img"/>
  </metadata>
  <manifest>
    <item id="cover-img" href="Images/cover.png" media-type="image/png"/>
    <item id="c1" href="Text/ch01.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="Text/ch02.xhtml" media-type="application/xhtml+xml"/>
    <item id="c3" href="Text/ch03.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="c1"/>
    <itemref idref="c2"/>
    <itemref idref="c3" linear="no"/>
  </spine>
</package>"#;

    let ch01 = r#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml">
<head><title>Chapter One</title></head>
<body>
<h1>The Beginning</h1>
<p>It was a bright cold day in April, and the clocks were striking thirteen.
Winston Smith, his chin nuzzled into his breast in an effort to escape the vile
wind, slipped quickly through the glass doors of Victory Mansions, though not
quickly enough to prevent a swirl of gritty dust from entering along with him.</p>
<p><img src="../Images/pic.png" alt="a test image" width="200" height="100"/></p>
<p>Text after the image continues here.  The hallway smelt of boiled cabbage and
old rag mats.  At one end of it a coloured poster, too large for indoor display,
had been tacked to the wall.</p>
</body></html>"#;

    // Several paragraphs for pagination testing.
    let mut ch02 = String::from("<html xmlns=\"http://www.w3.org/1999/xhtml\"><body>");
    for i in 0..80 {
        ch02.push_str(&format!(
            "<p>Paragraph number {} with filler text to grow the content so that \
             pagination produces several pages of output.</p>\n",
            i
        ));
    }
    ch02.push_str("</body></html>");

    let ch03 = "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>Hidden chapter.</p></body></html>";

    zip(&[
        ("mimetype", b"application/epub+zip", false),
        ("META-INF/container.xml", CONTAINER.as_bytes(), true),
        ("OEBPS/content.opf", opf.as_bytes(), true),
        ("OEBPS/Text/ch01.xhtml", ch01.as_bytes(), true),
        ("OEBPS/Text/ch02.xhtml", ch02.as_bytes(), true),
        ("OEBPS/Text/ch03.xhtml", ch03.as_bytes(), false),
        ("OEBPS/Images/pic.png", &PNG, false),
        ("OEBPS/Images/cover.png", &PNG, false),
    ])
}

/// A minimal EPUB that has *no* cover image declaration.
pub fn epub_without_cover() -> Vec<u8> {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
    <dc:title>No Cover Book</dc:title>
    <dc:creator opf:role="aut">Anonymous</dc:creator>
  </metadata>
  <manifest>
    <item id="c1" href="ch01.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="c1"/>
  </spine>
</package>"#;

    let ch01 = "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p>One paragraph.</p></body></html>";

    zip(&[
        ("mimetype", b"application/epub+zip", false),
        ("META-INF/container.xml", CONTAINER.as_bytes(), true),
        ("OEBPS/content.opf", opf.as_bytes(), true),
        ("OEBPS/ch01.xhtml", ch01.as_bytes(), false),
    ])
}

/// Truncated EPUB (missing EOCD) — should fail with `NotZip`.
#[allow(dead_code)] // not every test that includes this module uses it
pub fn truncated_epub() -> Vec<u8> {
    let full = minimal_epub();
    full[..full.len() - 30].to_vec()
}