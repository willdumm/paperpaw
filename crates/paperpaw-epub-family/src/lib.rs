//! The shared conversion of the EPUB, HTML, FictionBook, Markdown and comic
//! book plugins (`format-epub`, `format-html`, `format-fb2`, `format-markdown`,
//! `format-cbz`), with their `core.format` providers ([`provider`]). Each
//! plugin is a crate of its own (`plugins/format-*`) that declares its format
//! and calls [`serve`] with its provider.
//!
//! - EPUB: metadata from the package document; reading order from the spine;
//!   table of contents from the EPUB 3 navigation document or the EPUB 2 NCX.
//!   Chapters are converted on first use, streamed from the ZIP archive
//!   through an XHTML tokenizer, into a compact block format in the cache, so
//!   books of any size work on small devices.
//! - Supported markup: paragraphs, headings, lists, block quotes, line breaks,
//!   preformatted text, anchors and links, styles and images.
//! - HTML files show only a page's reading matter ([`HtmlDocument`]); also
//!   Markdown ([`MarkdownDocument`]), FictionBooks ([`Fb2Document`]) and comic
//!   book archives ([`CbzDocument`]).

#![no_std]

extern crate alloc;

mod archive;
mod cache_paths;
mod cached;
mod cbz;
mod cbz_panels;
mod convert;
mod css;
mod document;
mod fallible;
mod fb2;
mod fixed;
mod html;
mod markdown;
mod native_io;
mod obfuscation;
mod package;
mod pictures;
pub mod provider;
mod providers;
mod woff;

use alloc::vec;

use paperpaw_sdk::Id;

pub use archive::{BLOCK, EntryCipher};
pub use cbz::{CbzDocument, DIRECTION, LEFT_TO_RIGHT, PANELS, RIGHT_TO_LEFT};
pub use document::{EpubDocument, IMAGE_PART};
pub use fb2::Fb2Document;
pub use html::HtmlDocument;
pub use markdown::MarkdownDocument;
pub use native_io::{NativeIo, serve, serve_with_settings};
pub use providers::epub_plus_provider;
pub use providers::{cbz_provider, epub_provider, fb2_provider, html_provider, markdown_provider};

/// The text of the markup of a foreign element of the EPUB format
/// (`core.convert`, `docs/abi/document.md` 4.1): a `<math>` as the formula in its
/// linear form. `None` for markup that is no formula or gives no text.
#[must_use]
pub fn math_text(markup: &str) -> Option<alloc::string::String> {
    convert::math::text_of(markup)
}

pub const PLUGIN: Id = Id::new_static("format-epub");

/// Bytes at each end of a file that tell it from another of its size.
const ENDS: usize = 4096;

/// What tells the file at `path` from another of its name: its size and a
/// hash of its first and last 4 KB, where an archive keeps its directory
/// with the checksums of all it holds (storages tell no time a file was
/// changed). On the heap: books are opened deep in the stack.
pub fn fingerprint(
    storage: &dyn paperpaw_sdk::Storage,
    path: &str,
) -> Result<alloc::string::String, paperpaw_sdk::StorageError> {
    let size = storage.size(path)?;
    let mut ends = vec![0u8; 2 * ENDS];
    let (head, tail) = ends.split_at_mut(ENDS);
    let head = read_full(storage, path, 0, head)?;
    let tail = read_full(storage, path, size.saturating_sub(ENDS as u64), tail)?;
    ends.copy_within(ENDS..ENDS + tail, head);
    let hash = paperpaw_sdk::digest::fnv1a64(&ends[..head + tail]);
    Ok(alloc::format!("{size} {hash:016x}"))
}

/// [`fingerprint`] where a refused allocation is `OutOfMemory` and a
/// storage error is the document's.
pub(crate) fn fingerprint_with(
    storage: &dyn paperpaw_sdk::Storage,
    path: &str,
) -> Result<alloc::string::String, paperpaw_sdk::document::DocumentError> {
    let size = storage.size(path)?;
    let mut ends = fallible::zeroed(2 * ENDS)?;
    let (head, tail) = ends.split_at_mut(ENDS);
    let head = read_full(storage, path, 0, head)?;
    let tail = read_full(storage, path, size.saturating_sub(ENDS as u64), tail)?;
    ends.copy_within(ENDS..ENDS + tail, head);
    let hash = paperpaw_sdk::digest::fnv1a64(&ends[..head + tail]);
    fallible::try_format!("{size} {hash:016x}")
}

/// Fills `buf` from `offset` of `path` as far as the file goes; how much.
fn read_full(
    storage: &dyn paperpaw_sdk::Storage,
    path: &str,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, paperpaw_sdk::StorageError> {
    let mut filled = 0;
    while filled < buf.len() {
        match storage.read_at(path, offset + filled as u64, &mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Whether a file's first bytes are an EPUB's: a ZIP whose first entry
/// is `mimetype`, stored, saying `application/epub+zip` (as the format
/// asks), not any ZIP.
pub(crate) fn is_epub(head: &[u8]) -> bool {
    const MIME: &[u8] = b"application/epub+zip";
    let field = |at: usize| {
        head.get(at..at + 2)
            .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let (Some(method), Some(name), Some(extra)) = (field(8), field(26), field(28)) else {
        return false;
    };
    let data = 30 + name + extra;
    head.starts_with(b"PK\x03\x04")
        && method == 0
        && head.get(30..30 + name) == Some(&b"mimetype"[..])
        && head.get(data..data + MIME.len()) == Some(MIME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use alloc::vec::Vec;
    use paperpaw_sdk::MemoryStorage;
    use paperpaw_sdk::document::{Align, Block, BlockKind, Document, Locator, TextStyle};
    use paperpaw_sdk::lang::{Direction, Lang};
    use paperpaw_zip::testing::ZipBuilder;

    const CONTAINER: &str = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

    const OPF: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Die   Verwandlung</dc:title>
    <dc:creator>Franz Kafka</dc:creator>
    <dc:language>de</dc:language>
    <dc:subject>Novella</dc:subject>
    <dc:subject>Classics</dc:subject>
    <dc:description>&lt;p&gt;Gregor wakes up &amp;amp; finds&lt;/p&gt;&lt;p&gt;himself changed.&lt;/p&gt;</dc:description>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="c1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="text/ch%202.xhtml" media-type="application/xhtml+xml"/>
    <item id="css" href="style.css" media-type="text/css"/>
  </manifest>
  <spine><itemref idref="c1"/><itemref idref="c2"/></spine>
</package>"#;

    const NAV: &str = r#"<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
<body><nav epub:type="toc"><ol>
  <li><a href="text/ch1.xhtml">Erstes Kapitel</a>
    <ol><li><a href="text/ch1.xhtml#later">Später</a></li></ol></li>
  <li><a href="text/ch%202.xhtml">Zweites   Kapitel</a></li>
</ol></nav>
<nav epub:type="page-list"><ol><li><a href="text/ch1.xhtml#later">7</a></li></ol></nav>
</body></html>"#;

    const CH1: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE html>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Ignored</title>
<style>p { color: red }</style></head>
<body>
  <h1>I.</h1>
  <p>Als Gregor Samsa eines Morgens aus <em>unruhigen</em>
     Tr&#228;umen erwachte &#8212; fand er sich&nbsp;verwandelt.</p>
  <p>Zeile eins<br/>Zeile zwei</p>
  <ul><li>Punkt A</li><li>Punkt B</li></ul>
  <p id="later">Später.</p>
</body></html>"#;

    fn epub(ch2: String) -> MemoryStorage {
        epub_in(OPF, ch2)
    }

    /// The test book with package `opf`.
    fn epub_in(opf: &str, ch2: String) -> MemoryStorage {
        let zip = ZipBuilder::new()
            .stored("mimetype", "application/epub+zip")
            .deflated("META-INF/container.xml", CONTAINER)
            .deflated("OEBPS/content.opf", opf)
            .deflated("OEBPS/nav.xhtml", NAV)
            .deflated("OEBPS/text/ch1.xhtml", CH1)
            .deflated("OEBPS/text/ch 2.xhtml", ch2)
            .stored(
                "OEBPS/images/dot.png",
                &include_bytes!("../../../crates/paperpaw-image/tests/data/gray.png")[..],
            )
            .deflated(
                "OEBPS/style.css",
                "/* book styles */ .c { text-align: center } .hide { display: none }",
            )
            .build();
        MemoryStorage::new().with("books/test.epub", zip)
    }

    #[test]
    fn positions_as_koreader_writes_them() {
        // Text nodes and their characters as crengine keeps them: white
        // space folded, white space alone at the start of a block dropped.
        let ch2 = String::from(
            "<html><body><div><p>Eins</p><p>Zwei <b>fett</b> und  mehr</p></div>\n\
             <div><h2>Titel</h2><p>Drei &amp; vier\n   f\u{fc}nf</p><p>\n  Hallo</p>\
             <p>\n<em>x</em> y</p></div></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let blocks: Vec<u32> = {
            let mut at = Locator::new(1, 0);
            let mut starts = Vec::new();
            while let Some(block) = doc.block_at(&storage, at).unwrap() {
                starts.push(block.start);
                at = Locator::new(1, block.end);
            }
            starts
        };
        let xp = |offset| {
            let x = doc.xpointer(&storage, Locator::new(1, offset)).unwrap();
            String::from(x.strip_prefix("/body/DocFragment[2]/body/").unwrap())
        };
        assert_eq!(xp(blocks[0]), "div[1]/p[1]/text()[1].0");
        // "Zwei fett und mehr"
        assert_eq!(xp(blocks[1] + 2), "div[1]/p[2]/text()[1].2");
        assert_eq!(xp(blocks[1] + 5), "div[1]/p[2]/b[1]/text()[1].0");
        assert_eq!(xp(blocks[1] + 9), "div[1]/p[2]/text()[2].0");
        assert_eq!(xp(blocks[1] + 14), "div[1]/p[2]/text()[2].5");
        assert_eq!(xp(blocks[2]), "div[2]/h2[1]/text()[1].0");
        // "Drei & vier fünf": characters, not bytes.
        assert_eq!(xp(blocks[3] + 12), "div[2]/p[1]/text()[1].12");
        assert_eq!(xp(blocks[3] + 15), "div[2]/p[1]/text()[1].14");
        // The folded space before "Hallo" is in the node.
        assert_eq!(xp(blocks[4]), "div[2]/p[2]/text()[1].1");
        // The line break alone before <em> is no node.
        assert_eq!(xp(blocks[5]), "div[2]/p[3]/em[1]/text()[1].0");
        assert_eq!(xp(blocks[5] + 2), "div[2]/p[3]/text()[1].1");

        let at = |x: &str| {
            doc.locate_xpointer(&storage, &alloc::format!("/body/DocFragment[2]/body/{x}"))
                .map(|l| l.offset)
        };
        // Back again, also as KOReader writes them without [1].
        for (i, offset) in [
            (0, 0),
            (1, 2),
            (1, 5),
            (1, 9),
            (1, 14),
            (3, 15),
            (4, 0),
            (5, 2),
        ] {
            let x = xp(blocks[i] + offset);
            assert_eq!(at(&x), Some(blocks[i] + offset), "{x}");
        }
        assert_eq!(at("div/p[2]/text()[2].5"), Some(blocks[1] + 14));
        assert_eq!(at("div[1]/p[2]/b/text().1"), Some(blocks[1] + 6));
        // Elements, and text PaperPaw does not show: the block.
        assert_eq!(at("div[2]"), Some(blocks[2]));
        assert_eq!(at("div[2]/p[2]/text().0"), Some(blocks[4]));
        assert_eq!(at("div[1]/p[2]/b"), Some(blocks[1]));
        assert_eq!(
            doc.locate_xpointer(&storage, "/body/DocFragment[9]/body/p"),
            None
        );
        assert_eq!(doc.locate_xpointer(&storage, "nonsense"), None);
    }

    #[test]
    fn positions_go_on_in_split_paragraphs() {
        let words = "wort ".repeat(1500);
        let ch2 = alloc::format!("<html><body><p>{words}</p></body></html>");
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let first = doc.block_at(&storage, Locator::new(1, 0)).unwrap().unwrap();
        let second = doc
            .block_at(&storage, Locator::new(1, first.end))
            .unwrap()
            .unwrap();
        // The second block goes on after the first's text and the space
        // it was split at.
        let char = first.text.chars().count() + 1;
        let x = doc
            .xpointer(&storage, Locator::new(1, second.start + 3))
            .unwrap();
        assert_eq!(
            x,
            alloc::format!("/body/DocFragment[2]/body/p[1]/text()[1].{}", char + 3)
        );
        assert_eq!(
            doc.locate_xpointer(&storage, &x),
            Some(Locator::new(1, second.start + 3))
        );
    }

    #[test]
    fn embedded_fonts_are_listed_used_and_revealed() {
        let opf = OPF
            .replace(
                "<package xmlns=\"http://www.idpf.org/2007/opf\" version=\"3.0\">",
                "<package xmlns=\"http://www.idpf.org/2007/opf\" version=\"3.0\" unique-identifier=\"uid\">",
            )
            .replace(
                "<dc:language>de</dc:language>",
                "<dc:language>de</dc:language><dc:identifier id=\"uid\">urn:isbn:123</dc:identifier>",
            );
        let font: Vec<u8> = (0..1500).map(|i| (i % 253) as u8).collect();
        let mut hidden = font.clone();
        obfuscation::reveal(&mut hidden, obfuscation::Method::Idpf, "urn:isbn:123");
        let encryption = r#"<encryption xmlns="urn:oasis:names:tc:opendocument:xmlns:container"
            xmlns:enc="http://www.w3.org/2001/04/xmlenc#"><enc:EncryptedData>
            <enc:EncryptionMethod Algorithm="http://www.idpf.org/2008/embedding"/>
            <enc:CipherData><enc:CipherReference URI="OEBPS/fonts/Fancy.ttf"/></enc:CipherData>
            </enc:EncryptedData></encryption>"#;
        let zip = ZipBuilder::new()
            .stored("mimetype", "application/epub+zip")
            .deflated("META-INF/container.xml", CONTAINER)
            .deflated("META-INF/encryption.xml", encryption)
            .deflated("OEBPS/content.opf", opf.as_str())
            .deflated("OEBPS/nav.xhtml", NAV)
            .deflated("OEBPS/text/ch1.xhtml", CH1)
            .deflated(
                "OEBPS/text/ch 2.xhtml",
                "<html><body><p class=\"fancy\">Schmuck <b>fett</b></p><p>Normal</p></body></html>",
            )
            .stored("OEBPS/fonts/Fancy.ttf", &hidden[..])
            .deflated(
                "OEBPS/style.css",
                "@font-face { font-family: Fancy; src: url(fonts/Fancy.ttf) } .fancy { font-family: Fancy }",
            )
            .build();
        let storage = MemoryStorage::new().with("books/test.epub", zip);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let fonts = doc.fonts(&storage);
        assert_eq!(fonts.len(), 1);
        assert_eq!(
            (fonts[0].family, fonts[0].bold, fonts[0].italic),
            (1, false, false)
        );
        assert_eq!(doc.font_data(&storage, 0).unwrap(), font);
        let fancy = doc.block_at(&storage, Locator::new(1, 0)).unwrap().unwrap();
        assert_eq!(fancy.style_at(0).family(), 1);
        // Bold inside keeps the family.
        let bold = fancy.text.find("fett").unwrap();
        assert_eq!(fancy.style_at(bold), TextStyle::BOLD.with_family(1));
        let plain = doc
            .block_at(&storage, Locator::new(1, fancy.end))
            .unwrap()
            .unwrap();
        assert_eq!(plain.style_at(0).family(), 0);
        // Without the book's styles there are no embedded fonts either.
        let plain_doc = EpubDocument::open_with(&storage, "books/test.epub", false).unwrap();
        assert!(plain_doc.fonts(&storage).is_empty());
    }

    #[test]
    fn woff_fonts_come_out_as_their_font() {
        let woff = include_bytes!("../tests/data/atkinson-subset.woff");
        let zip = ZipBuilder::new()
            .stored("mimetype", "application/epub+zip")
            .deflated("META-INF/container.xml", CONTAINER)
            .deflated("OEBPS/content.opf", OPF)
            .deflated("OEBPS/nav.xhtml", NAV)
            .deflated("OEBPS/text/ch1.xhtml", CH1)
            .deflated(
                "OEBPS/text/ch 2.xhtml",
                "<html><body><p class=\"web\">Web</p></body></html>",
            )
            .stored("OEBPS/fonts/Web.woff", &woff[..])
            .deflated(
                "OEBPS/style.css",
                "@font-face { font-family: Web; src: url(fonts/Web.woff) format('woff') } \
                 .web { font-family: Web }",
            )
            .build();
        let storage = MemoryStorage::new().with("books/web.epub", zip);
        let doc = EpubDocument::open(&storage, "books/web.epub").unwrap();
        assert_eq!(doc.fonts(&storage).len(), 1);
        let font = doc.font_data(&storage, 0).unwrap();
        // A TrueType font again, as the reader's fonts read it.
        assert_eq!(&font[..4], &[0, 1, 0, 0]);
        let ttf = include_bytes!("../tests/data/atkinson-subset.ttf");
        assert!(font.len() >= ttf.len() - 64 && font.len() <= ttf.len() + 64);
    }

    fn blocks(
        storage: &MemoryStorage,
        doc: &EpubDocument,
        section: u32,
    ) -> Vec<(BlockKind, String)> {
        let mut at = Locator::new(section, 0);
        let mut out = Vec::new();
        while let Some(block) = doc.block_at(storage, at).unwrap() {
            assert!(block.end > at.offset || at.offset < block.start);
            at = Locator::new(section, block.end);
            out.push((block.kind, block.text));
        }
        out
    }

    #[test]
    fn links_lead_within_and_out_of_the_book() {
        let ch2 = String::from(
            "<html><body><p>Siehe <a href=\"ch1.xhtml#later\">später<sup>1</sup></a> \
             und <a href=\"#end\">unten</a>.</p>\
             <p>Mehr <a href=\"https://example.org/x?a=1&amp;b=2\">im Netz</a>.</p>\
             <p id=\"end\">Ende <a>ohne Ziel</a>.</p></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let links = doc.links(&storage, 1, 0, u32::MAX);
        let hrefs: Vec<&str> = links.iter().map(|l| l.href.as_str()).collect();
        assert_eq!(
            hrefs,
            [
                "OEBPS/text/ch1.xhtml#later",
                "OEBPS/text/ch 2.xhtml#end",
                "https://example.org/x?a=1&b=2"
            ]
        );
        // The ranges cover the link texts.
        let first = doc.block_at(&storage, Locator::new(1, 0)).unwrap().unwrap();
        let text_of = |link: &paperpaw_sdk::document::Link| {
            let from = first.text_index(link.start);
            let to = first.text_index(link.end);
            String::from(&first.text[from..to])
        };
        assert_eq!(text_of(&links[0]), "später1");
        assert_eq!(text_of(&links[1]), "unten");
        // Only those overlapping a range.
        let tail = doc.links(&storage, 1, links[1].start, u32::MAX);
        assert_eq!(tail.len(), 2);
        // Into another chapter, at the anchor.
        let later = doc.link_target(&storage, &links[0].href).unwrap();
        assert_eq!(later.section, 0);
        let block = doc.block_at(&storage, later).unwrap().unwrap();
        assert_eq!(block.text, "Später.");
        let end = doc.link_target(&storage, &links[1].href).unwrap();
        let block = doc.block_at(&storage, end).unwrap().unwrap();
        assert_eq!(block.text, "Ende ohne Ziel.");
        assert_eq!(doc.link_target(&storage, &links[2].href), None);
    }

    #[test]
    fn reads_metadata_chapters_and_toc() {
        let ch2 = String::from("<html><body><p>Zweites.</p></body></html>");
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let metadata = &doc.metadata().clone();
        assert_eq!(metadata.title.as_deref(), Some("Die Verwandlung"));
        assert_eq!(metadata.authors, ["Franz Kafka"]);
        assert_eq!(metadata.language.as_deref(), Some("de"));
        assert_eq!(metadata.subjects, ["Novella", "Classics"]);
        // The printed edition's pages: from the anchor on, also in the
        // chapters after it.
        let later = doc.toc_target(&storage, 1).unwrap();
        assert_eq!(doc.page_label(&storage, Locator::new(0, 0)), None);
        assert_eq!(doc.page_label(&storage, later).as_deref(), Some("7"));
        assert_eq!(
            doc.page_label(&storage, Locator::new(1, 0)).as_deref(),
            Some("7")
        );
        assert_eq!(doc.sections(), 2);
        assert_eq!(
            metadata.description.as_deref(),
            Some("Gregor wakes up & finds himself changed.")
        );
        // Also when read from the cache.
        let again = EpubDocument::open(&storage, "books/test.epub").unwrap();
        assert_eq!(again.metadata().subjects, ["Novella", "Classics"]);
        assert_eq!(again.metadata().description, metadata.description);

        let ch1 = blocks(&storage, &doc, 0);
        let texts: Vec<&str> = ch1.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(
            texts,
            [
                "I.",
                "Als Gregor Samsa eines Morgens aus unruhigen Träumen erwachte — fand er sich\u{a0}verwandelt.",
                "Zeile eins\nZeile zwei",
                "•\u{a0}Punkt A",
                "•\u{a0}Punkt B",
                "Später."
            ]
        );
        assert_eq!(ch1[0].0, BlockKind::Heading(1));
        assert_eq!(blocks(&storage, &doc, 1)[0].1, "Zweites.");

        assert_toc(&storage, &doc);

        // A second open reads the package from the cache.
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        assert_eq!(doc.metadata(), metadata);
        assert_toc(&storage, &doc);
    }

    fn assert_toc(storage: &MemoryStorage, doc: &EpubDocument) {
        let titles: Vec<(String, u8)> = (0..doc.toc_len(storage))
            .map(|i| doc.toc_entry(storage, i).unwrap())
            .map(|e| (e.title, e.level))
            .collect();
        assert_eq!(
            titles,
            [
                (String::from("Erstes Kapitel"), 0),
                (String::from("Später"), 1),
                (String::from("Zweites Kapitel"), 0)
            ]
        );
        assert_eq!(doc.toc_target(storage, 2), Some(Locator::new(1, 0)));
        // The anchor points at the block with id="later".
        let later = doc.toc_target(storage, 1).unwrap();
        assert_eq!(later.section, 0);
        let block = doc.block_at(storage, later).unwrap().unwrap();
        assert_eq!(block.text, "Später.");
        assert!(doc.progress(Locator::new(1, 0)) > 0.5);
    }

    /// The blocks of chapter 2.
    fn chapter_blocks(storage: &MemoryStorage) -> Vec<Block> {
        let doc = EpubDocument::open(storage, "books/test.epub").unwrap();
        let mut blocks = Vec::new();
        let mut at = Locator::new(1, 0);
        while let Some(block) = doc.block_at(storage, at).unwrap() {
            at = Locator::new(1, block.end);
            blocks.push(block);
        }
        blocks
    }

    #[test]
    fn alignment_keeps_sides_and_logical_ends_apart() {
        let body = |dir: &str| {
            alloc::format!(
                "<html dir=\"{dir}\"><body>\
                 <p style=\"text-align: right\">{t}</p>\
                 <p style=\"text-align: left\">{t}</p>\
                 <p style=\"text-align: start\">{t}</p>\
                 <p style=\"text-align: end\">{t}</p></body></html>",
                t = "\u{646}\u{635}"
            )
        };
        for dir in ["rtl", "ltr"] {
            let blocks = chapter_blocks(&epub(body(dir)));
            let found: Vec<Align> = blocks.iter().map(|b| b.align).collect();
            assert_eq!(
                found,
                [Align::Right, Align::Left, Align::Start, Align::End],
                "{dir}"
            );
        }
    }

    #[test]
    fn blocks_know_their_direction_and_language() {
        let ch2 = String::from(
            "<html lang=\"ar\" dir=\"rtl\"><body>\
             <p>\u{645}\u{631}\u{62d}\u{628}\u{627} <span lang=\"en\">hello</span></p>\
             <p style=\"text-align: right\">\u{646}\u{635}</p>\
             <p align=\"left\">\u{646}\u{635}</p>\
             <p dir=\"ltr\" lang=\"de\">Links <span dir=\"rtl\">bleibt</span></p>\
             <p dir=\"auto\">abc</p></body></html>",
        );
        let blocks = chapter_blocks(&epub(ch2));
        let ar = Lang::parse("ar");
        let found: Vec<(Direction, Lang, Align)> =
            blocks.iter().map(|b| (b.dir, b.lang, b.align)).collect();
        assert_eq!(
            found,
            [
                (Direction::Rtl, ar, Align::Auto),
                // `right` and `left` are the page's sides in either direction;
                // the layout puts them where the paragraph's lines start or end.
                (Direction::Rtl, ar, Align::Right),
                (Direction::Rtl, ar, Align::Left),
                // An inline `dir` sets no paragraph's.
                (Direction::Ltr, Lang::parse("de"), Align::Auto),
                // `auto`: from the text, kept for its pieces.
                (Direction::Ltr, ar, Align::Auto),
            ]
        );
        // English inside Arabic: its run says so.
        let first = &blocks[0];
        let hello = first.text.find("hello").unwrap();
        assert_eq!(first.lang_of(first.style_at(hello)), Lang::parse("en"));
        assert_eq!(first.lang_of(first.style_at(0)), ar);
        assert_eq!(
            first.inline_langs.as_deref(),
            Some(&[Lang::parse("en")][..])
        );
    }

    #[test]
    fn inline_text_is_set_apart_by_dir_bdi_and_bdo() {
        let ch2 = String::from(
            "<html><body>\
             <p>\u{5d0} <span dir=\"ltr\">C++!</span> <bdi>x</bdi> <bdo dir=\"rtl\">ab</bdo></p>\
             <p><span dir=\"rtl\"> </span></p>\
             <p>\u{5d1}<em dir=\"ltr\">a <span dir=\"rtl\">\u{5d2}</span></em></p>\
             </body></html>",
        );
        let blocks = chapter_blocks(&epub(ch2));
        let texts: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                // The spaces between stay outside.
                "\u{5d0} \u{2066}C++!\u{2069} \u{2068}x\u{2069} \u{202e}ab",
                // Nested, the innermost closed first; the block's end
                // drops the closing controls as it drops spaces, and a
                // block of them alone is none.
                "\u{5d1}\u{2066}a \u{2067}\u{5d2}",
            ]
        );
    }

    #[test]
    fn highlights_kept_by_xpointer_find_their_words_past_a_dir_span() {
        // Cache version 28 wrote this paragraph without the controls that
        // set the span apart; a highlight it kept holds XPointers into
        // the book's text nodes, which the controls do not change.
        let ch2 = String::from(
            "<html><body><p>Lies <span dir=\"rtl\">\u{5d0}\u{5d1}</span> weiter hier.</p></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let block = doc.block_at(&storage, Locator::new(1, 0)).unwrap().unwrap();
        assert!(block.text.contains('\u{2067}'));
        let at = |x: &str| {
            let full = alloc::format!("/body/DocFragment[2]/body/{x}");
            let found = doc.locate_xpointer(&storage, &full).unwrap();
            // And back: the same XPointer, as a highlight keeps it.
            let again = doc.xpointer(&storage, found).unwrap();
            assert_eq!(again, full);
            &block.text[block.text_index(found.offset)..]
        };
        // "weiter hier.", its start and the end of "hier".
        assert!(at("p[1]/text()[2].1").starts_with("weiter"));
        assert!(at("p[1]/text()[2].8").starts_with("hier."));
        // The Hebrew in the span, and the text before it.
        assert!(at("p[1]/span[1]/text()[1].0").starts_with('\u{5d0}'));
        assert!(at("p[1]/text()[1].0").starts_with("Lies"));
    }

    /// Every character one wide, lines 10 high.
    struct Units;

    impl paperpaw_layout::Typesetter for Units {
        fn advance(&self, _: paperpaw_layout::Face, _: char) -> f32 {
            1.0
        }

        fn kern(&self, _: paperpaw_layout::Face, _: char, _: char) -> f32 {
            0.0
        }

        fn line(&self, _: paperpaw_layout::Face) -> (f32, f32) {
            (8.0, 10.0)
        }
    }

    /// A page's lines as text with the level of each run.
    fn page_lines(page: &paperpaw_layout::Page) -> Vec<(String, Vec<u8>)> {
        page.lines
            .iter()
            .map(|l| (l.text.clone(), l.runs.iter().map(|r| r.level).collect()))
            .collect()
    }

    #[test]
    fn a_paragraph_of_50000_characters_is_laid_out_alike_from_anywhere() {
        // As Word saves a book: the whole chapter one paragraph, Latin
        // and numbers in the Arabic.
        let mut text = String::new();
        let (mut k, mut shown) = (0, 0);
        while shown < 50_000 {
            let latin = alloc::format!("Word {k}!");
            let arabic = alloc::format!("\u{645}\u{631}\u{62d}\u{628}\u{627} \u{628}\u{643} {k}. ");
            text.push_str(&alloc::format!(
                "{arabic}<span dir=\"ltr\">{latin}</span> (\u{646}\u{635}) "
            ));
            shown += arabic.chars().count() + latin.chars().count() + 6;
            k += 1;
        }
        let storage = epub(alloc::format!(
            "<html lang=\"ar\" dir=\"rtl\"><body><p>{text}</p></body></html>"
        ));
        let pieces = chapter_blocks(&storage);
        assert!(pieces.len() > 15, "{}", pieces.len());
        assert!(pieces[1..].iter().all(|b| b.continues));
        let last = pieces.len() - 1;
        assert!(pieces[..last].iter().all(|b| b.continued) && !pieces[last].continued);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let style = paperpaw_layout::Style::new(0.0, 0.0, 10.0, false);
        let kept = paperpaw_layout::PieceStarts::new();
        let cx =
            paperpaw_layout::LayoutContext::new(&doc, &storage, 60.0, &style, &Units).pieces(&kept);
        // Forward, page by page.
        let mut pages = Vec::new();
        let mut at = Locator::new(1, 0);
        while at.section == 1 {
            let page = paperpaw_layout::layout_page(&cx, at, 400.0).unwrap();
            if page.lines.is_empty() {
                break;
            }
            at = page.end;
            pages.push(page);
        }
        assert!(pages.len() > 10, "{}", pages.len());
        // Latin set apart at level 2 in the right-to-left paragraph, far
        // into it as at its start.
        let last = page_lines(pages.last().unwrap());
        assert!(last.iter().any(|(_, levels)| levels.contains(&2)));
        // A page three quarters in, nothing kept, and with no place to
        // keep anything: the same lines at the same levels.
        let page = &pages[pages.len() * 3 / 4];
        let cold = paperpaw_layout::PieceStarts::new();
        for cx in [
            paperpaw_layout::LayoutContext::new(&doc, &storage, 60.0, &style, &Units).pieces(&cold),
            paperpaw_layout::LayoutContext::new(&doc, &storage, 60.0, &style, &Units),
        ] {
            let again = paperpaw_layout::layout_page(&cx, page.start, 400.0).unwrap();
            assert_eq!(page_lines(&again), page_lines(page));
        }
        assert!(cold.len() > 10);
    }

    #[test]
    fn a_book_in_a_right_to_left_language_runs_right_to_left() {
        let opf = OPF.replace(
            "<dc:language>de</dc:language>",
            "<dc:language>he</dc:language>",
        );
        let ch2 = String::from(
            "<html><body><p>\u{5e9}\u{5dc}\u{5d5}\u{5dd}</p><p>123</p>\
             <p style=\"direction: ltr; text-align: left\">abc</p></body></html>",
        );
        let blocks = chapter_blocks(&epub_in(&opf, ch2));
        let found: Vec<(Direction, Align)> = blocks.iter().map(|b| (b.dir, b.align)).collect();
        assert_eq!(
            found,
            [
                (Direction::Rtl, Align::Auto),
                // Without a letter, the book's direction.
                (Direction::Rtl, Align::Auto),
                (Direction::Ltr, Align::Left),
            ]
        );
        assert!(blocks.iter().take(2).all(|b| b.lang == Lang::parse("he")));
    }

    #[test]
    fn keeps_styles_and_alignment() {
        let ch2 = String::from(
            "<html><body><center><p>Mitte <b>fett <i>beides</i></b>              <span style=\"font-style: italic\">kursiv</span></p></center>             <p>Normal <em>betont <span style=\"font-style:normal\">aufrecht</span></em></p>             <p align=\"right\">Rechts</p></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let block = doc.block_at(&storage, Locator::new(1, 0)).unwrap().unwrap();
        assert_eq!(block.text, "Mitte fett beides kursiv");
        assert_eq!(block.align, Align::Center);
        let styled: Vec<(&str, TextStyle)> = block
            .runs
            .iter()
            .map(|r| (&block.text[r.start as usize..r.end as usize], r.style))
            .collect();
        assert_eq!(
            styled,
            [
                ("fett ", TextStyle::BOLD),
                ("beides", TextStyle::BOLD_ITALIC),
                ("kursiv", TextStyle::ITALIC)
            ]
        );
        let second = doc
            .block_at(&storage, Locator::new(1, block.end))
            .unwrap()
            .unwrap();
        assert_eq!(second.align, Align::Auto);
        assert_eq!(second.style_at(7), TextStyle::ITALIC);
        assert_eq!(second.style_at(second.text.len() - 1), TextStyle::REGULAR);
        let third = doc
            .block_at(&storage, Locator::new(1, second.end))
            .unwrap()
            .unwrap();
        assert_eq!((third.text.as_str(), third.align), ("Rechts", Align::Right));
    }

    #[test]
    fn pictures_decoded_when_their_page_shows() {
        let ch2 = String::from(
            "<html><body><p>Vorher</p><img src=\"../images/dot.png\" alt=\"Punkt\"/></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let first = doc.block_at(&storage, Locator::new(1, 0)).unwrap().unwrap();
        let block = doc
            .block_at(&storage, Locator::new(1, first.end))
            .unwrap()
            .unwrap();
        // Laid out at its size, not decoded yet.
        assert_eq!(block.kind, BlockKind::Image);
        let image = block.image.unwrap();
        assert_eq!((image.width, image.height), (37, 23));
        assert!(
            paperpaw_sdk::Storage::size(&storage, &image.path).is_err(),
            "not decoded with its chapter"
        );
        // Decoded when asked, before its page is drawn; then nothing to do.
        let decoded = doc.prepare_image(&storage, &image).unwrap();
        assert_eq!((decoded.width, decoded.height), (37, 23));
        assert!(paperpaw_sdk::Storage::size(&storage, &decoded.path).is_ok());
        assert_eq!(doc.prepare_image(&storage, &decoded), None);
    }

    /// An alternative text of three-byte characters longer than a record
    /// holds, so the record's limit falls inside a character.
    #[test]
    fn long_alternative_texts_are_cut_between_characters() {
        let alt = "日".repeat(1320);
        let ch2 = alloc::format!(
            "<html><body><img src=\"../images/missing.png\" alt=\"{alt}\"/>\
             <img src=\"../images/dot.png\" alt=\"{alt}\"/><p>Danach</p></body></html>"
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let found = blocks(&storage, &doc, 1);
        let kinds: Vec<BlockKind> = found.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(
            kinds,
            [BlockKind::Paragraph, BlockKind::Image, BlockKind::Paragraph]
        );
        // The missing picture's alternative text, cut where a character
        // ends, as is the shown one's.
        for (_, text) in &found[..2] {
            assert!(text.len() > 3000 && text.len() < 4000, "{}", text.len());
            assert!(text.chars().all(|c| c == '日'));
        }
        assert_eq!(found[2].1, "Danach");
    }

    #[test]
    fn decodes_images_into_the_cache() {
        let ch2 = String::from(
            "<html><body><p>Vorher</p><svg><image xlink:href=\"../images/dot.png\"/></svg>             <img src=\"../images/missing.png\" alt=\"Ein  Bild\"/><p>Nachher</p></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let mut at = Locator::new(1, 0);
        let mut found = Vec::new();
        while let Some(block) = doc.block_at(&storage, at).unwrap() {
            at = Locator::new(1, block.end);
            let size = block.image.as_ref().map(|i| (i.width, i.height));
            found.push((block.kind, block.text.clone(), size));
        }
        assert_eq!(
            found,
            [
                (BlockKind::Paragraph, String::from("Vorher"), None),
                (BlockKind::Image, String::new(), Some((37, 23))),
                // A missing image becomes its alternative text.
                (BlockKind::Paragraph, String::from("Ein Bild"), None),
                (BlockKind::Paragraph, String::from("Nachher"), None),
            ]
        );
    }

    #[test]
    fn applies_stylesheets() {
        let ch2 = String::from(
            "<html><head><style>p.b { font-weight: bold }</style></head><body>             <p class=\"c\">Mitte</p><p class=\"x hide\">weg <b>auch weg</b></p>             <p class=\"b\">Fett</p><p>Normal</p></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let mut at = Locator::new(1, 0);
        let mut found = Vec::new();
        while let Some(block) = doc.block_at(&storage, at).unwrap() {
            at = Locator::new(1, block.end);
            found.push((block.text.clone(), block.align, block.style_at(0)));
        }
        assert_eq!(
            found,
            [
                (String::from("Mitte"), Align::Center, TextStyle::REGULAR),
                (String::from("Fett"), Align::Auto, TextStyle::BOLD),
                (String::from("Normal"), Align::Auto, TextStyle::REGULAR),
            ]
        );
    }

    #[test]
    fn keeps_the_books_indents_and_spaces() {
        let ch2 = String::from(
            "<html><head><style>.head { padding-bottom: 1em }              .first { text-indent: 0; margin-top: 1.2em } p { margin: 0 }              div.box { text-indent: 2em; margin-bottom: 3em }</style></head><body>             <p class=\"head\">Title</p><p class=\"first\">One</p><p>Two</p>             <div class=\"box\"><p>Three</p></div><p>Four</p></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let mut at = Locator::new(1, 0);
        let mut found = Vec::new();
        while let Some(block) = doc.block_at(&storage, at).unwrap() {
            at = Locator::new(1, block.end);
            found.push((block.text.clone(), block.indent, block.space));
        }
        let row = |t: &str, i, s| (String::from(t), i, s);
        assert_eq!(
            found,
            [
                row("Title", None, Some(0)),
                // The heading's padding plus the larger of the margins.
                row("One", Some(0), Some(220)),
                row("Two", None, Some(0)),
                // Indents are inherited.
                row("Three", Some(200), Some(0)),
                row("Four", None, Some(300)),
            ]
        );
        let plain = EpubDocument::open_with(&storage, "books/test.epub", false).unwrap();
        let block = plain
            .block_at(&storage, Locator::new(1, 0))
            .unwrap()
            .unwrap();
        assert_eq!((block.indent, block.space), (None, None));
    }

    #[test]
    fn keeps_the_books_text_sizes() {
        let ch2 = String::from(
            "<html><head><style>.title { font-size: 1.3em } .note { font-size: 80% } \
             div.small { font-size: small } h2 { font-size: 150% }</style></head><body>\
             <p class=\"title\">Title</p><p>Body</p><div class=\"small\">\
             <p class=\"note\">Note</p></div><h2>Part</h2></body></html>",
        );
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let mut at = Locator::new(1, 0);
        let mut found = Vec::new();
        while let Some(block) = doc.block_at(&storage, at).unwrap() {
            at = Locator::new(1, block.end);
            found.push((block.text.clone(), block.size));
        }
        let row = |t: &str, s| (String::from(t), s);
        assert_eq!(
            found,
            [
                row("Title", Some(130)),
                row("Body", None),
                // 80 % of `small` (89 %).
                row("Note", Some(71)),
                row("Part", Some(150)),
            ]
        );
    }

    #[test]
    fn ignores_stylesheets_without_publisher_styles() {
        let ch2 = String::from(
            "<html><head><style>p.b { font-weight: bold }</style></head><body>\
             <p class=\"c\">Mitte</p><p class=\"b\">Fett?</p>\
             <p style=\"font-style: italic\">Kursiv?</p><p><b>Fett</b></p></body></html>",
        );
        let storage = epub(ch2);
        // With styles first, so both caches exist side by side.
        let styled = EpubDocument::open(&storage, "books/test.epub").unwrap();
        assert_eq!(
            styled
                .block_at(&storage, Locator::new(1, 0))
                .unwrap()
                .unwrap()
                .align,
            Align::Center
        );
        let doc = EpubDocument::open_with(&storage, "books/test.epub", false).unwrap();
        let mut at = Locator::new(1, 0);
        let mut found = Vec::new();
        while let Some(block) = doc.block_at(&storage, at).unwrap() {
            at = Locator::new(1, block.end);
            found.push((block.text.clone(), block.align, block.style_at(0)));
        }
        assert_eq!(
            found,
            [
                (String::from("Mitte"), Align::Auto, TextStyle::REGULAR),
                (String::from("Fett?"), Align::Auto, TextStyle::REGULAR),
                (String::from("Kursiv?"), Align::Auto, TextStyle::REGULAR),
                // Markup stays.
                (String::from("Fett"), Align::Auto, TextStyle::BOLD),
            ]
        );
    }

    #[test]
    fn own_stylesheets_apply_after_the_books() {
        let ch2 = String::from(
            "<html><head><style>p.c { text-align: center }</style></head><body>\
             <p class=\"c\">Mitte</p></body></html>",
        );
        let storage = epub(ch2);
        use paperpaw_sdk::Storage;
        let align = |storage: &MemoryStorage| {
            let doc = EpubDocument::open(storage, "books/test.epub").unwrap();
            doc.block_at(storage, Locator::new(1, 0))
                .unwrap()
                .unwrap()
                .align
        };
        assert_eq!(align(&storage), Align::Center);
        // For all books of the folder, then this one: the last wins.
        storage
            .write("books/styles.css", b"p.c { text-align: left }")
            .unwrap();
        assert_eq!(align(&storage), Align::Left);
        storage
            .write("books/test.css", b"p.c { text-align: right }")
            .unwrap();
        assert_eq!(align(&storage), Align::Right);
        // Without them, the book's own again.
        storage.remove("books/styles.css").unwrap();
        storage.remove("books/test.css").unwrap();
        assert_eq!(align(&storage), Align::Center);
    }

    #[test]
    fn plugins_stylesheets_apply_before_ones_own() {
        let ch2 = String::from(
            "<html><head><style>p.c { text-align: center }</style></head><body>\
             <p class=\"c\">Mitte</p></body></html>",
        );
        let storage = epub(ch2);
        use paperpaw_sdk::{OpenOptions, Storage};
        let align = |storage: &MemoryStorage, options: &OpenOptions| {
            let doc = EpubDocument::open_options(storage, "books/test.epub", options).unwrap();
            doc.block_at(storage, Locator::new(1, 0))
                .unwrap()
                .unwrap()
                .align
        };
        let themed = OpenOptions::default().css(String::from("p.c { text-align: right }"));
        assert_eq!(align(&storage, &themed), Align::Right);
        // One's own stylesheet comes after the plugins' and wins.
        storage
            .write("books/styles.css", b"p.c { text-align: left }")
            .unwrap();
        assert_eq!(align(&storage, &themed), Align::Left);
        storage.remove("books/styles.css").unwrap();
        // Without the publisher's styles, none of them.
        let plain = themed.clone().publisher_styles(false);
        assert_eq!(align(&storage, &plain), Align::Auto);
        assert_eq!(align(&storage, &OpenOptions::default()), Align::Center);
    }

    #[test]
    fn stylesheets_found_when_prepared_serve_one_opening() {
        let ch2 = String::from(
            "<html><head><style>p.c { text-align: center }</style></head><body>\
             <p class=\"c\">Mitte</p></body></html>",
        );
        let storage = epub(ch2);
        use crate::document::PreparedCss;
        use paperpaw_sdk::{OpenOptions, Storage};
        let kept = PreparedCss::default();
        let align = |storage: &MemoryStorage, options: &OpenOptions| {
            let doc =
                EpubDocument::open_prepared(storage, "books/test.epub", options, &kept).unwrap();
            // The first chapter converted, the book opens at once.
            doc.block_at(storage, Locator::new(0, 0)).unwrap();
            doc.block_at(storage, Locator::new(1, 0))
                .unwrap()
                .unwrap()
                .align
        };
        let options = OpenOptions::default();
        storage
            .write("books/styles.css", b"p.c { text-align: left }")
            .unwrap();
        // Not converted yet: nothing is kept.
        assert!(!EpubDocument::prepared_keeping(
            &storage,
            "books/test.epub",
            &options,
            &kept
        ));
        assert_eq!(align(&storage, &options), Align::Left);
        assert!(EpubDocument::prepared_keeping(
            &storage,
            "books/test.epub",
            &options,
            &kept
        ));
        assert_eq!(align(&storage, &options), Align::Left);
        // Each opening after that looks again.
        storage.remove("books/styles.css").unwrap();
        assert_eq!(align(&storage, &options), Align::Center);
        // Kept for other options, they are not used.
        storage
            .write("books/styles.css", b"p.c { text-align: left }")
            .unwrap();
        assert!(EpubDocument::prepared_keeping(
            &storage,
            "books/test.epub",
            &options,
            &kept
        ));
        storage
            .write("books/styles.css", b"p.c { text-align: right }")
            .unwrap();
        let themed = OpenOptions::default().css(String::from("p { font-weight: bold }"));
        assert_eq!(align(&storage, &themed), Align::Right);
    }

    #[test]
    fn splits_long_paragraphs_and_reuses_the_cache() {
        let words: Vec<String> = (0..3000).map(|i| alloc::format!("w{i}")).collect();
        let ch2 = alloc::format!("<html><body><p>{}</p></body></html>", words.join(" "));
        let storage = epub(ch2);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let ch2 = blocks(&storage, &doc, 1);
        assert!(ch2.len() > 3);
        let joined: Vec<&str> = ch2.iter().flat_map(|(_, t)| t.split_whitespace()).collect();
        assert_eq!(joined, words.iter().map(String::as_str).collect::<Vec<_>>());

        // A second open uses the cached conversion.
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        assert_eq!(blocks(&storage, &doc, 1).len(), ch2.len());
    }

    #[test]
    fn an_epub_is_told_by_its_mimetype_entry_not_any_zip() {
        let epub = ZipBuilder::new()
            .stored("mimetype", "application/epub+zip")
            .deflated("META-INF/container.xml", "<container/>")
            .build();
        assert!(super::is_epub(&epub[..epub.len().min(512)]));
        // A ZIP of something else, or the mimetype compressed or later.
        let other = ZipBuilder::new().stored("page.png", "png").build();
        let packed = ZipBuilder::new()
            .deflated("mimetype", "application/epub+zip")
            .build();
        let later = ZipBuilder::new()
            .stored("a.txt", "a")
            .stored("mimetype", "application/epub+zip")
            .build();
        for zip in [other, packed, later] {
            assert!(!super::is_epub(&zip));
        }
        assert!(!super::is_epub(b"PK"));
        assert!(!super::is_epub(b""));
    }
    /// The texts of the blocks of section 1 of the test book.
    fn texts(ch2: &str) -> Vec<String> {
        math_blocks(ch2, true)
    }

    /// The texts of the blocks of section 1: with the foreign elements replaced
    /// by the text of the hook (`math_text`, as the host does) where `hook`.
    fn math_blocks(ch2: &str, hook: bool) -> Vec<String> {
        let storage = epub(String::from(ch2));
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let mut at = Locator::new(1, 0);
        let mut out = Vec::new();
        while let Some(block) = doc.block_at(&storage, at).unwrap() {
            at = Locator::new(1, block.end);
            let mut text = block.text.clone();
            for note in block.annotations.iter().rev().filter(|n| n.is_foreign()) {
                assert!(note.text.starts_with("<math"), "{}", note.text);
                if hook && let Some(said) = math_text(&note.text) {
                    text.replace_range(note.start as usize..note.end as usize, &said);
                }
            }
            out.push(text);
        }
        out
    }

    #[test]
    fn mathml_is_read_as_linear_text() {
        let html =
            |math: &str| alloc::format!("<html><body><p>Es gilt {math} immer.</p></body></html>");
        let m = |inner: &str| {
            alloc::format!(r#"<math xmlns="http://www.w3.org/1998/Math/MathML">{inner}</math>"#)
        };
        let fraction = m("<mfrac><mi>a</mi><mrow><mi>b</mi><mo>+</mo><mn>1</mn></mrow></mfrac>");
        assert_eq!(texts(&html(&fraction)), ["Es gilt a/(b + 1) immer."]);
        let power = m(
            "<msup><mi>x</mi><mn>2</mn></msup><mo>+</mo><msub><mi>y</mi><mi>i</mi></msub>\
            <mo>=</mo><msup><mi>e</mi><mrow><mi>n</mi><mo>+</mo><mn>1</mn></mrow></msup>",
        );
        assert_eq!(
            texts(&html(&power)),
            ["Es gilt x² + y_i = e^(n + 1) immer."]
        );
        let root = m(
            "<msqrt><msup><mi>a</mi><mn>2</mn></msup><mo>+</mo><msup><mi>b</mi><mn>2</mn></msup></msqrt>\
            <mo>&#x2212;</mo><mroot><mi>x</mi><mn>3</mn></mroot>",
        );
        assert_eq!(texts(&html(&root)), ["Es gilt √(a² + b²) − ³√x immer."]);
        // Display math is a block of its own, between the paragraph's halves.
        let block = r#"<math display="block"><mrow><mo>&#x2212;</mo><mn>3</mn></mrow></math>"#;
        assert_eq!(texts(&html(block)), ["Es gilt", "−3", "immer."]);
    }

    #[test]
    fn without_a_hook_a_formula_is_its_alttext_or_its_leaves() {
        let html =
            |math: &str| alloc::format!("<html><body><p>Es gilt {math} immer.</p></body></html>");
        let alt = r#"<math alttext="a durch b"><mfrac><mi>a</mi><mi>b</mi></mfrac></math>"#;
        assert_eq!(math_blocks(&html(alt), false), ["Es gilt a durch b immer."]);
        let leaves = "<math><mi>x</mi><mo>=</mo><mn>1</mn><semantics><annotation>TeX</annotation></semantics></math>";
        assert_eq!(math_blocks(&html(leaves), false), ["Es gilt x = 1 immer."]);
        // An element with no text says nothing and is no foreign element.
        assert_eq!(math_blocks(&html("<math/>"), false), ["Es gilt immer."]);
        // The hook's text goes where the formula's was, and where a space
        // before it was collapsed it does not eat the space.
        assert_eq!(math_blocks(&html(alt), true), ["Es gilt a/b immer."]);
    }

    /// The format's answer to the host (`core.format`, ops 2, 3 and 8) for the
    /// block of section 1 at `offset`: the foreign element it writes into the
    /// block stream, as the host reads it.
    #[test]
    fn a_math_book_hands_its_formula_to_the_host_in_its_block_stream() {
        use paperpaw_sdk::native::stage_schemas::core_format_v1 as stage;
        let html = r#"<html><body><p>Es gilt <math alttext="a durch b"><mfrac><mi>a</mi><mi>b</mi></mfrac></math> immer.</p></body></html>"#;
        let storage = epub(String::from(html));
        let mut provider = epub_provider();
        let mut ask = |op: u32, document: u32, section: u32| {
            let call = stage::FmtCall::new(
                op,
                document,
                section,
                0,
                0,
                0,
                0,
                1,
                0,
                0,
                0,
                "books/test.epub",
                &[],
            );
            let mut input = vec![0_u8; 2048];
            let n = stage::input_encode(&[stage::Record::FmtCall(call)], &mut input).unwrap();
            let mut out = vec![0_u8; 4096];
            let used = provider.call(&storage, &input[..n], &mut out).unwrap();
            out.truncate(used);
            out
        };
        ask(2, 1, 0);
        // Not converted yet, the book opened "preparing": the host's
        // `prepare` calls open it, then convert it (#510).
        ask(3, 1, 0);
        ask(3, 1, 0);
        let reply = ask(8, 1, 1);
        let rows: Vec<_> = stage::reply_decode(&reply)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut text = String::new();
        let mut foreign = Vec::new();
        for row in &rows {
            match row {
                stage::Record::FmtTextPart(part) => text.push_str(part.text),
                stage::Record::FmtRuby(ruby) => {
                    foreign.push((ruby.kind, ruby.start, ruby.end, ruby.text))
                }
                _ => {}
            }
        }
        // The text the format says for the formula without a hook, and the
        // element over it as a `doc_ruby` of the foreign kind.
        assert_eq!(text, "Es gilt a durch b immer.");
        let [(kind, start, end, markup)] = foreign[..] else {
            panic!("{foreign:?}");
        };
        assert_eq!(
            kind,
            3 + u32::from(paperpaw_sdk::document::Annotation::FOREIGN)
        );
        assert_eq!(&text[start as usize..end as usize], "a durch b");
        assert!(
            markup.starts_with(
                "<math alttext=\"a durch b\"><mfrac><mi>a</mi><mi>b</mi></mfrac></math>"
            )
        );
        // The hook plugin's text for it, as the host puts it there.
        assert_eq!(math_text(markup).as_deref(), Some("a/b"));
    }

    /// An element left open inside a formula (`<mspace>` without `/>`) ends
    /// with it: the text after `</math>` is the chapter's again.
    #[test]
    fn a_formula_ends_with_its_element_where_one_inside_is_left_open() {
        let html = "<html><body><p>Es gilt <math alttext=\"x y\"><mi>x</mi><mspace width=\"1em\">\
            <mi>y</mi></math> immer.</p><p>Weiter.</p></body></html>";
        assert_eq!(math_blocks(html, false), ["Es gilt x y immer.", "Weiter."]);
        // The markup handed on is whole, its elements closed.
        let storage = epub(String::from(html));
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let block = doc.block_at(&storage, Locator::new(1, 0)).unwrap().unwrap();
        let [note] = &block.annotations[..] else {
            panic!("{:?}", block.annotations);
        };
        assert!(
            note.text
                .starts_with("<math alttext=\"x y\"><mi>x</mi><mspace><mi>y</mi></mspace></math>"),
            "{}",
            note.text
        );
    }

    #[test]
    fn a_formula_too_long_for_a_record_keeps_its_own_text() {
        let long = "<mi>x</mi>".repeat(120);
        let html =
            alloc::format!("<html><body><p>Es gilt <math>{long}</math> immer.</p></body></html>");
        let storage = epub(html);
        let doc = EpubDocument::open(&storage, "books/test.epub").unwrap();
        let block = doc.block_at(&storage, Locator::new(1, 0)).unwrap().unwrap();
        assert!(block.annotations.is_empty(), "{:?}", block.annotations);
        assert!(block.text.starts_with("Es gilt x x x"));
    }

    #[test]
    fn mathml_with_a_sum_matrix_and_annotation() {
        let m = |inner: &str| alloc::format!("<html><body><p>{inner}</p></body></html>");
        let sum = "<math><munderover><mo>&#x2211;</mo><mrow><mi>i</mi><mo>=</mo><mn>1</mn></mrow><mi>n</mi></munderover>\
            <msub><mi>a</mi><mi>i</mi></msub></math>";
        assert_eq!(texts(&m(sum)), ["∑_(i = 1)^n a_i"]);
        let semantics = "<math><semantics><mi>x</mi><annotation encoding=\"TeX\">x_{1}</annotation></semantics></math>";
        assert_eq!(texts(&m(semantics)), ["x"]);
        let matrix = "<math><mfenced open=\"[\" close=\"]\"><mtable><mtr><mtd><mn>1</mn></mtd><mtd><mn>2</mn></mtd></mtr>\
            <mtr><mtd><mn>3</mn></mtd><mtd><mn>4</mn></mtd></mtr></mtable></mfenced></math>";
        assert_eq!(texts(&m(matrix)), ["[1 2\n3 4]"]);
    }
}
