//! A book's archive, with the entries `META-INF/encryption.xml` lists as
//! encrypted with AES in CBC mode (W3C XML Encryption, `xmlenc#aes128-cbc`
//! or `#aes256-cbc`, as OCF uses it) decrypted as they are read, given a
//! cipher that holds the key ([`EntryCipher`]). Each such entry is its IV
//! (the first block), then the content in whole blocks, PKCS#7-padded, and
//! deflated before it was encrypted where the book says so (or, where it
//! says nothing, as the cipher says).
//!
//! Decrypted bytes stay in memory: an encrypted entry is never read in
//! place ([`Archive::stored_range`] is `None` for it), and nothing here
//! writes it out.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::ops::Deref;

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress, inflate_flags};
use paperpaw_sdk::Storage;
use paperpaw_sdk::xml::{Token, local_name};
use paperpaw_sdk::zip::{Entry, EntryReader, ZipArchive, ZipError};

use crate::fallible;

/// An AES block.
pub const BLOCK: usize = 16;

/// The key of a book's encrypted entries: decrypts whole blocks in CBC mode.
pub trait EntryCipher {
    /// Decrypts `data`, whole [`BLOCK`]s, in place. `iv` is the block
    /// before `data` and is left as the last block of `data` as it was
    /// (encrypted), so the next call goes on from there.
    ///
    /// # Errors
    ///
    /// Where the key cannot decrypt (it is not there, or the device's
    /// cipher refused).
    fn decrypt_cbc(&self, iv: &mut [u8; BLOCK], data: &mut [u8]) -> Result<(), ZipError>;

    /// Whether an entry whose encryption says nothing about compression
    /// was deflated before it was encrypted (some schemes always deflate).
    fn deflated_unless_said(&self) -> bool {
        false
    }
}

/// An entry the archive decrypts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Encrypted {
    name: String,
    /// Raw deflate after decryption.
    deflated: bool,
}

/// What decrypts the entries that are encrypted.
#[derive(Clone)]
struct Keys {
    cipher: Rc<dyn EntryCipher>,
    entries: Vec<Encrypted>,
}

impl fmt::Debug for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keys")
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

/// A book's ZIP archive, decrypting its encrypted entries where it was given
/// their key. Everything else is the archive's own ([`Deref`]).
#[derive(Debug, Clone)]
pub(crate) struct Archive {
    zip: ZipArchive,
    keys: Option<Keys>,
}

impl Deref for Archive {
    type Target = ZipArchive;

    fn deref(&self) -> &ZipArchive {
        &self.zip
    }
}

/// The algorithms of encrypted entries this reads.
const ALGORITHMS: [&str; 2] = [
    "http://www.w3.org/2001/04/xmlenc#aes128-cbc",
    "http://www.w3.org/2001/04/xmlenc#aes256-cbc",
];

impl Archive {
    /// The archive with no entry decrypted.
    pub(crate) fn plain(zip: ZipArchive) -> Self {
        Self { zip, keys: None }
    }

    /// The archive with the entries its `META-INF/encryption.xml` lists as
    /// AES-CBC decrypted by `cipher`. A book without that file has none.
    pub(crate) fn decrypting(
        storage: &dyn Storage,
        zip: ZipArchive,
        cipher: Rc<dyn EntryCipher>,
    ) -> Result<Self, paperpaw_sdk::document::DocumentError> {
        let mut archive = Self::plain(zip);
        let entries = encrypted_entries(storage, &archive, cipher.deflated_unless_said())?;
        archive.keys = Some(Keys { cipher, entries });
        Ok(archive)
    }

    /// How `entry` is decrypted, where it is.
    fn encrypted(&self, entry: &Entry) -> Option<(&Rc<dyn EntryCipher>, bool)> {
        let keys = self.keys.as_ref()?;
        let found = keys.entries.iter().find(|e| e.name == entry.name)?;
        Some((&keys.cipher, found.deflated))
    }

    /// As [`ZipArchive::stored_range`]; `None` for an encrypted entry,
    /// whose bytes in place are not its content.
    pub(crate) fn stored_range(
        &self,
        storage: &dyn Storage,
        entry: &Entry,
    ) -> Result<Option<(u64, u64)>, ZipError> {
        if self.encrypted(entry).is_some() {
            return Ok(None);
        }
        self.zip.stored_range(storage, entry)
    }

    /// As [`ZipArchive::reader`], decrypting an encrypted entry.
    pub(crate) fn reader(
        &self,
        storage: &dyn Storage,
        entry: &Entry,
    ) -> Result<Reader<'_>, ZipError> {
        let raw = self.zip.reader(storage, entry)?;
        Ok(match self.encrypted(entry) {
            None => Reader::Plain(raw),
            Some((cipher, deflated)) => {
                Reader::Decrypting(Box::new(Decrypting::new(raw, cipher.clone(), deflated)?))
            }
        })
    }

    /// As [`ZipArchive::stream`], decrypting an encrypted entry.
    pub(crate) fn stream(
        &self,
        storage: &dyn Storage,
        entry: &Entry,
        sink: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), ZipError> {
        let mut reader = self.reader(storage, entry)?;
        loop {
            let chunk = reader.chunk(storage)?;
            if chunk.is_empty() || !sink(chunk) {
                return Ok(());
            }
        }
    }
}

/// The entries `META-INF/encryption.xml` lists as AES-CBC, by their names
/// in the archive.
fn encrypted_entries(
    storage: &dyn Storage,
    archive: &Archive,
    deflated_unless_said: bool,
) -> Result<Vec<Encrypted>, paperpaw_sdk::document::DocumentError> {
    if archive
        .entry(storage, "META-INF/encryption.xml")
        .map_err(crate::package::error)?
        .is_none()
    {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    let (mut aes, mut uri, mut deflated) = (false, None::<String>, None);
    let mut failed = None;
    crate::package::tokenize(storage, archive, "META-INF/encryption.xml", &mut |token| {
        if failed.is_some() {
            return;
        }
        match token {
            Token::Start { name, attrs, .. } => match local_name(name) {
                "EncryptedData" => (aes, uri, deflated) = (false, None, None),
                "EncryptionMethod" => {
                    let algorithm = attrs.get("Algorithm").unwrap_or_default();
                    aes = ALGORITHMS.contains(&algorithm.trim());
                }
                "CipherReference" => {
                    uri = attrs
                        .get("URI")
                        .and_then(|u| crate::package::try_resolve("", &u).ok())
                        .map(|(path, _)| path);
                }
                "Compression" => {
                    deflated = attrs.get("Method").map(|m| m.trim() == "8");
                }
                _ => {}
            },
            Token::End { name } if local_name(name) == "EncryptedData" => {
                if let (true, Some(name)) = (aes, uri.take()) {
                    let deflated = deflated.unwrap_or(deflated_unless_said);
                    failed = fallible::push(&mut entries, Encrypted { name, deflated }).err();
                }
            }
            _ => {}
        }
    })?;
    match failed {
        Some(e) => Err(e),
        None => Ok(entries),
    }
}

/// An entry read a piece at a time, decrypted where it is encrypted.
pub(crate) enum Reader<'a> {
    Plain(EntryReader<'a>),
    Decrypting(Box<Decrypting<'a>>),
}

impl fmt::Debug for Reader<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reader::Plain(r) => r.fmt(f),
            Reader::Decrypting(_) => f.write_str("Reader::Decrypting"),
        }
    }
}

impl Reader<'_> {
    /// The next bytes, as many as are at hand; empty at the end.
    pub(crate) fn chunk(&mut self, storage: &dyn Storage) -> Result<&[u8], ZipError> {
        match self {
            Reader::Plain(r) => r.chunk(storage),
            Reader::Decrypting(d) => d.chunk(storage),
        }
    }

    /// Reads the next bytes into `out`; how many, 0 at the end.
    pub(crate) fn read(
        &mut self,
        storage: &dyn Storage,
        out: &mut [u8],
    ) -> Result<usize, ZipError> {
        match self {
            Reader::Plain(r) => r.read(storage, out),
            Reader::Decrypting(d) => d.read(storage, out),
        }
    }
}

/// Encrypted bytes decrypted at a time: a multiple of the block, below the
/// most a host cipher takes in one call (3,584 bytes).
const CIPHER_CHUNK: usize = 2048;
/// The deflate history.
const WINDOW: usize = 32 * 1024;

/// An encrypted entry being read: its bytes as the archive gives them,
/// decrypted, unpadded and inflated where they were deflated.
pub(crate) struct Decrypting<'a> {
    raw: EntryReader<'a>,
    cipher: Rc<dyn EntryCipher>,
    iv: [u8; BLOCK],
    /// The IV was read (the entry's first block).
    has_iv: bool,
    /// `buf[start..end]` decrypted and not yet passed on; `buf[cut..len]`
    /// encrypted bytes held back (the last block may be the padding).
    buf: Vec<u8>,
    start: usize,
    end: usize,
    cut: usize,
    len: usize,
    /// The archive gave its last byte; the last block was decrypted.
    raw_done: bool,
    last: bool,
    /// Inflating: the decoder, its window and where it is written next.
    inflate: Option<(Vec<DecompressorOxide>, Vec<u8>, usize)>,
    /// Bytes at hand not yet taken, `left` from `ready` on, in the window
    /// when inflating, else in `buf`.
    ready: usize,
    left: usize,
    done: bool,
}

fn zeroed(len: usize) -> Result<Vec<u8>, ZipError> {
    let mut v = Vec::new();
    v.try_reserve_exact(len)
        .map_err(|_| ZipError::OutOfMemory)?;
    v.resize(len, 0);
    Ok(v)
}

impl<'a> Decrypting<'a> {
    fn new(
        raw: EntryReader<'a>,
        cipher: Rc<dyn EntryCipher>,
        deflated: bool,
    ) -> Result<Self, ZipError> {
        // The window first, the one large piece.
        let inflate = if deflated {
            let window = zeroed(WINDOW)?;
            let mut decoder: Vec<DecompressorOxide> = Vec::new();
            decoder
                .try_reserve_exact(1)
                .map_err(|_| ZipError::OutOfMemory)?;
            // Made in place: as a value first, its 10 KB would be on the stack.
            decoder.resize_with(1, DecompressorOxide::default);
            Some((decoder, window, 0))
        } else {
            None
        };
        Ok(Self {
            raw,
            cipher,
            iv: [0; BLOCK],
            has_iv: false,
            buf: zeroed(CIPHER_CHUNK + BLOCK)?,
            start: 0,
            end: 0,
            cut: 0,
            len: 0,
            raw_done: false,
            last: false,
            inflate,
            ready: 0,
            left: 0,
            done: false,
        })
    }

    /// Decrypts the next bytes, once those decrypted before are passed on.
    fn refill(&mut self, storage: &dyn Storage) -> Result<(), ZipError> {
        if !self.has_iv {
            self.has_iv = true;
            let mut got = 0;
            while got < BLOCK {
                let n = self.raw.read(storage, &mut self.iv[got..])?;
                if n == 0 {
                    return Err(ZipError::Invalid("encrypted entry without its IV"));
                }
                got += n;
            }
        }
        self.buf.copy_within(self.cut..self.len, 0);
        self.len -= self.cut;
        (self.start, self.end, self.cut) = (0, 0, 0);
        while self.len < self.buf.len() && !self.raw_done {
            let n = self.raw.read(storage, &mut self.buf[self.len..])?;
            if n == 0 {
                self.raw_done = true;
            }
            self.len += n;
        }
        let n = if self.raw_done {
            if self.len == 0 || !self.len.is_multiple_of(BLOCK) {
                return Err(ZipError::Invalid("encrypted entry not in whole blocks"));
            }
            self.len
        } else {
            // Full: the last block is held back, it may be the padding.
            self.len - BLOCK
        };
        self.cipher.decrypt_cbc(&mut self.iv, &mut self.buf[..n])?;
        (self.end, self.cut) = (n, n);
        if self.raw_done {
            self.last = true;
            let pad = usize::from(self.buf[n - 1]);
            if pad == 0
                || pad > BLOCK
                || self.buf[n - pad..n].iter().any(|&b| usize::from(b) != pad)
            {
                return Err(ZipError::Invalid("bad padding: wrong key?"));
            }
            self.end -= pad;
        }
        Ok(())
    }

    /// Makes bytes ready unless some are, or the entry is at its end.
    fn more(&mut self, storage: &dyn Storage) -> Result<(), ZipError> {
        while self.left == 0 && !self.done {
            if self.start == self.end && !self.last {
                self.refill(storage)?;
            }
            let Some((decoder, window, position)) = &mut self.inflate else {
                (self.ready, self.left) = (self.start, self.end - self.start);
                self.start = self.end;
                self.done = self.last && self.left == 0;
                continue;
            };
            let flags = if self.last {
                0
            } else {
                inflate_flags::TINFL_FLAG_HAS_MORE_INPUT
            };
            let (status, consumed, written) = decompress(
                &mut decoder[0],
                &self.buf[self.start..self.end],
                window,
                *position,
                flags,
            );
            self.start += consumed;
            (self.ready, self.left) = (*position, written);
            *position = (*position + written) & (WINDOW - 1);
            match status {
                TINFLStatus::Done => self.done = true,
                TINFLStatus::HasMoreOutput => {}
                TINFLStatus::NeedsMoreInput if !self.last || self.start < self.end => {}
                TINFLStatus::NeedsMoreInput => {
                    return Err(ZipError::Invalid("truncated deflate data"));
                }
                _ => return Err(ZipError::Invalid("corrupt deflate data")),
            }
        }
        Ok(())
    }

    fn at_hand(&self, n: usize) -> &[u8] {
        let range = self.ready..self.ready + n;
        match &self.inflate {
            Some((_, window, _)) => &window[range],
            None => &self.buf[range],
        }
    }

    fn chunk(&mut self, storage: &dyn Storage) -> Result<&[u8], ZipError> {
        self.more(storage)?;
        let n = core::mem::take(&mut self.left);
        Ok(self.at_hand(n))
    }

    fn read(&mut self, storage: &dyn Storage, out: &mut [u8]) -> Result<usize, ZipError> {
        self.more(storage)?;
        let n = self.left.min(out.len());
        out[..n].copy_from_slice(self.at_hand(n));
        self.ready += n;
        self.left -= n;
        Ok(n)
    }
}

#[cfg(test)]
#[path = "archive_tests.rs"]
mod tests;
