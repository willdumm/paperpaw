use super::*;
use alloc::string::ToString;
use paperpaw_sdk::MemoryStorage;
use paperpaw_sdk::document::{Document, Locator};
use paperpaw_zip::testing::ZipBuilder;

use crate::EpubDocument;

/// A stand-in block cipher for the plumbing: a block XOR the key. CBC,
/// padding and inflating around it are what is tested.
struct Toy([u8; BLOCK]);

impl EntryCipher for Toy {
    fn decrypt_cbc(&self, iv: &mut [u8; BLOCK], data: &mut [u8]) -> Result<(), ZipError> {
        assert_eq!(data.len() % BLOCK, 0);
        for block in data.as_chunks_mut::<BLOCK>().0 {
            let encrypted: [u8; BLOCK] = *block;
            for (i, b) in block.iter_mut().enumerate() {
                *b ^= self.0[i] ^ iv[i];
            }
            *iv = encrypted;
        }
        Ok(())
    }

    fn deflated_unless_said(&self) -> bool {
        true
    }
}

const KEY: [u8; BLOCK] = *b"0123456789abcdef";

/// `plain` as an encrypted entry: IV, then CBC over the PKCS#7-padded bytes.
fn encrypt(key: &[u8; BLOCK], plain: &[u8]) -> Vec<u8> {
    let pad = BLOCK - plain.len() % BLOCK;
    let mut data = plain.to_vec();
    data.extend(core::iter::repeat_n(pad as u8, pad));
    let mut iv: [u8; BLOCK] = core::array::from_fn(|i| (i * 7 + 3) as u8);
    let mut out = iv.to_vec();
    for block in data.as_chunks::<BLOCK>().0 {
        let c: [u8; BLOCK] = core::array::from_fn(|i| block[i] ^ iv[i] ^ key[i]);
        out.extend_from_slice(&c);
        iv = c;
    }
    out
}

fn raw_deflate(data: &[u8]) -> Vec<u8> {
    miniz_oxide::deflate::compress_to_vec(data, 6)
}

/// Long text that does not repeat much, so its deflate stream is long too.
fn text(len: usize) -> Vec<u8> {
    let mut seed = 12345u32;
    (0..len)
        .map(|_| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            b"abcdefghij klmnopqrstuvwxyz.\n"[(seed >> 16) as usize % 29]
        })
        .collect()
}

fn encryption_xml(entries: &[(&str, Option<&str>)]) -> String {
    let mut xml = String::from(
        r#"<encryption xmlns="urn:oasis:names:tc:opendocument:xmlns:container"
        xmlns:enc="http://www.w3.org/2001/04/xmlenc#">"#,
    );
    for (uri, compression) in entries {
        xml.push_str(r#"<enc:EncryptedData><enc:EncryptionMethod Algorithm="http://www.w3.org/2001/04/xmlenc#aes128-cbc"/>"#);
        if let Some(method) = compression {
            xml.push_str(&alloc::format!(
                r#"<enc:EncryptionProperties><enc:EncryptionProperty><Compression xmlns="http://www.idpf.org/2016/encryption#compression" Method="{method}" OriginalLength="1"/></enc:EncryptionProperty></enc:EncryptionProperties>"#
            ));
        }
        xml.push_str(&alloc::format!(
            r#"<enc:CipherData><enc:CipherReference URI="{uri}"/></enc:CipherData></enc:EncryptedData>"#
        ));
    }
    xml.push_str("</encryption>");
    xml
}

fn open(zip: Vec<u8>, key: [u8; BLOCK]) -> (MemoryStorage, Archive) {
    let storage = MemoryStorage::new().with("a.epub", zip);
    let archive = ZipArchive::open(&storage, "a.epub").unwrap();
    let archive = Archive::decrypting(&storage, archive, Rc::new(Toy(key))).unwrap();
    (storage, archive)
}

fn read_all(storage: &MemoryStorage, archive: &Archive, name: &str) -> Result<Vec<u8>, ZipError> {
    let entry = archive.entry(storage, name).unwrap().unwrap();
    let mut data = Vec::new();
    archive.stream(storage, &entry, &mut |chunk| {
        data.extend_from_slice(chunk);
        true
    })?;
    Ok(data)
}

#[test]
fn deflated_entries_are_decrypted_and_inflated_across_chunks_and_windows() {
    // Over the 32 KiB window and many cipher chunks; stored and deflated
    // in the archive both.
    let plain = text(100_000);
    let sealed = encrypt(&KEY, &raw_deflate(&plain));
    let zip = ZipBuilder::new()
        .deflated(
            "META-INF/encryption.xml",
            encryption_xml(&[("a.html", None), ("b.html", None)]),
        )
        .stored("a.html", sealed.clone())
        .deflated("b.html", sealed)
        .stored("c.html", "plain")
        .build();
    let (storage, archive) = open(zip, KEY);
    assert_eq!(read_all(&storage, &archive, "a.html").unwrap(), plain);
    assert_eq!(read_all(&storage, &archive, "b.html").unwrap(), plain);
    // Read a few bytes at a time too.
    let entry = archive.entry(&storage, "a.html").unwrap().unwrap();
    let mut reader = archive.reader(&storage, &entry).unwrap();
    let (mut got, mut buf) = (Vec::new(), [0u8; 7]);
    loop {
        let n = reader.read(&storage, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
    }
    assert_eq!(got, plain);
    // Never read in place; plain entries still are.
    assert_eq!(archive.stored_range(&storage, &entry).unwrap(), None);
    let c = archive.entry(&storage, "c.html").unwrap().unwrap();
    assert!(archive.stored_range(&storage, &c).unwrap().is_some());
    assert_eq!(read_all(&storage, &archive, "c.html").unwrap(), b"plain");
}

#[test]
fn compression_the_book_names_wins_over_the_ciphers_default() {
    for len in [0, 1, 15, 16, 17, 2047, 2048, 2049, 2064, 5000] {
        let plain = text(len);
        let zip = ZipBuilder::new()
            .deflated(
                "META-INF/encryption.xml",
                encryption_xml(&[("raw", Some("0")), ("z", Some("8"))]),
            )
            .stored("raw", encrypt(&KEY, &plain))
            .stored("z", encrypt(&KEY, &raw_deflate(&plain)))
            .build();
        let (storage, archive) = open(zip, KEY);
        assert_eq!(read_all(&storage, &archive, "raw").unwrap(), plain, "{len}");
        assert_eq!(read_all(&storage, &archive, "z").unwrap(), plain, "{len}");
    }
}

#[test]
fn a_wrong_key_or_a_cut_entry_is_an_error_not_garbage() {
    let plain = text(3000);
    let sealed = encrypt(&KEY, &plain);
    let zip = ZipBuilder::new()
        .deflated(
            "META-INF/encryption.xml",
            encryption_xml(&[("x", Some("0")), ("cut", Some("0")), ("short", Some("0"))]),
        )
        .stored("x", sealed.clone())
        .stored("cut", &sealed[..sealed.len() - 5])
        .stored("short", &sealed[..10])
        .build();
    let (storage, archive) = open(zip.clone(), *b"fedcba9876543210");
    assert!(read_all(&storage, &archive, "x").is_err());
    let (storage, archive) = open(zip, KEY);
    assert!(read_all(&storage, &archive, "cut").is_err());
    assert!(read_all(&storage, &archive, "short").is_err());
}

#[test]
fn an_encrypted_book_opens_with_its_key() {
    let container = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let opf = r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Sealed</dc:title></metadata>
  <manifest><item id="c1" href="text/ch%201.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#;
    let chapter = "<html><body><p>The secret words.</p></body></html>";
    let zip = ZipBuilder::new()
        .stored("mimetype", "application/epub+zip")
        .deflated("META-INF/container.xml", container)
        .deflated(
            "META-INF/encryption.xml",
            encryption_xml(&[("OEBPS/text/ch%201.xhtml", None)]),
        )
        .deflated("OEBPS/content.opf", opf)
        .stored(
            "OEBPS/text/ch 1.xhtml",
            encrypt(&KEY, &raw_deflate(chapter.as_bytes())),
        )
        .build();
    let storage = MemoryStorage::new().with("books/s.epub", zip);
    let options = paperpaw_sdk::OpenOptions::default();
    let doc = EpubDocument::open_encrypted(&storage, "books/s.epub", &options, Rc::new(Toy(KEY)))
        .unwrap();
    assert_eq!(doc.metadata().title.as_deref(), Some("Sealed"));
    let block = doc.block_at(&storage, Locator::new(0, 0)).unwrap().unwrap();
    assert_eq!(block.text.to_string(), "The secret words.");
}
