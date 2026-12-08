//! Reading pictures for a chapter: the size of a picture from its head,
//! and its decoding from the archive or from a file in storage.

use alloc::vec::Vec;

use crate::archive::Archive;
use paperpaw_sdk::Storage;
use paperpaw_sdk::document::DocumentError;
use paperpaw_sdk::zip::Entry;

use super::*;

/// Reads part of a file in storage.
struct StorageSource<'a> {
    storage: &'a dyn Storage,
    path: &'a str,
    offset: u64,
    end: u64,
}

impl paperpaw_sdk::image::Source for StorageSource<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, paperpaw_sdk::image::ImageError> {
        let left = (self.end - self.offset).min(buf.len() as u64) as usize;
        if left == 0 {
            return Ok(0);
        }
        let n = self
            .storage
            .read_at(self.path, self.offset, &mut buf[..left])
            .map_err(|_| paperpaw_sdk::image::ImageError::Io)?;
        self.offset += n as u64;
        Ok(n)
    }
}

/// Bytes read from a picture to tell its size.
const SIZE_HEAD: usize = 16 * 1024;

/// The size of picture `path` of the archive, from its first bytes.
pub(super) fn image_size(
    storage: &dyn Storage,
    archive: &Archive,
    path: &str,
) -> Option<(u32, u32)> {
    let entry = archive.entry(storage, path).ok()??;
    let mut head = Vec::new();
    head.try_reserve_exact(SIZE_HEAD).ok()?;
    head.resize(SIZE_HEAD, 0);
    let mut filled = 0;
    match archive.stored_range(storage, &entry).ok()? {
        Some((offset, len)) => {
            let want = (len as usize).min(SIZE_HEAD);
            while filled < want {
                let n = storage
                    .read_at(
                        archive.path(),
                        offset + filled as u64,
                        &mut head[filled..want],
                    )
                    .ok()?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
        }
        None => {
            let mut reader = archive.reader(storage, &entry).ok()?;
            while filled < SIZE_HEAD {
                let n = reader.read(storage, &mut head[filled..]).ok()?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
        }
    }
    paperpaw_sdk::image::dimensions(&head[..filled])
}

/// A compressed entry of the archive, inflated as it is read.
struct EntrySource<'a> {
    storage: &'a dyn Storage,
    reader: crate::archive::Reader<'a>,
}

impl paperpaw_sdk::image::Source for EntrySource<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, paperpaw_sdk::image::ImageError> {
        self.reader
            .read(self.storage, buf)
            .map_err(|_| paperpaw_sdk::image::ImageError::Io)
    }
}

/// A source whose first bytes were read to tell its format, given again
/// first.
struct Headed<'a> {
    head: [u8; 8],
    len: usize,
    at: usize,
    rest: &'a mut dyn paperpaw_sdk::image::Source,
}

impl paperpaw_sdk::image::Source for Headed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, paperpaw_sdk::image::ImageError> {
        if self.at < self.len {
            let n = (self.len - self.at).min(buf.len());
            buf[..n].copy_from_slice(&self.head[self.at..self.at + n]);
            self.at += n;
            return Ok(n);
        }
        self.rest.read(buf)
    }
}

/// Decodes the image at `path` in the archive into the cache file
/// `cache`, in colour with `color`, else gray. Stored entries are read in
/// place, compressed ones inflated as they are decoded (or, with memory
/// short for both at once, inflated to a temporary file first).
pub(crate) fn decode_image(
    storage: &dyn Storage,
    archive: &Archive,
    path: &str,
    cache: &str,
    dir: &str,
    fit: Fit,
    color: bool,
) -> Result<(), DocumentError> {
    let entry = archive
        .entry(storage, path)
        .map_err(error)?
        .ok_or(DocumentError::Malformed(alloc::borrow::Cow::Borrowed(
            "missing image",
        )))?;
    decode_entry(storage, archive, &entry, cache, dir, fit, color)
}

/// Decodes the image of archive entry `entry` as [`decode_image`] does.
pub(crate) fn decode_entry(
    storage: &dyn Storage,
    archive: &Archive,
    entry: &Entry,
    cache: &str,
    dir: &str,
    fit: Fit,
    color: bool,
) -> Result<(), DocumentError> {
    if let Some((offset, len)) = archive.stored_range(storage, entry).map_err(error)? {
        return decode_range(
            storage,
            archive.path(),
            offset,
            offset + len,
            cache,
            fit,
            color,
        );
    }
    // A picture that would hold a window beside the reader's goes through a
    // file of its own, one at a time (#316: a 1600 x 1000 PNG in a deflated
    // entry peaked at 260 KiB, 214 KiB so). Otherwise a reader that finds no
    // memory ends it here: the copy below asks for the same and would be
    // refused again, after two writes to the card (its file made and
    // removed) on every try (#250).
    if !through_file(storage, archive, entry) {
        let streamed = {
            let reader = archive.reader(storage, entry).map_err(error)?;
            let mut source = EntrySource { storage, reader };
            decode_source(storage, &mut source, cache, fit, color)
        };
        if streamed != Err(paperpaw_sdk::image::ImageError::OutOfMemory) {
            return streamed.map_err(image_error);
        }
    }
    let temp = alloc::format!("{dir}/image.tmp");
    storage.write(&temp, &[])?;
    let mut failed = None;
    // Counted: a decrypted entry is not as long as its size says.
    let mut copied_len = 0u64;
    let copied = archive.stream(storage, entry, &mut |chunk| {
        failed = storage.append(&temp, chunk).err();
        copied_len += chunk.len() as u64;
        failed.is_none()
    });
    let result = match (copied, failed) {
        (Err(e), _) => Err(error(e)),
        (Ok(()), Some(e)) => Err(DocumentError::Storage(e)),
        (Ok(()), None) => decode_range(storage, &temp, 0, copied_len, cache, fit, color),
    };
    // On every way out: a copy that found no memory left an empty file
    // behind (#250).
    let _ = storage.remove(&temp);
    result
}

/// The deflate history: a picture's data this long fits one window.
const HISTORY: u64 = 32 * 1024;

/// The bytes the rows of the PNG that starts with `head` make, filter bytes
/// included; `None` where `head` does not reach its header.
fn png_data(head: &[u8]) -> Option<u64> {
    let at = |i: usize| -> Option<u64> {
        let bytes: [u8; 4] = head.get(i..i + 4)?.try_into().ok()?;
        Some(u64::from(u32::from_be_bytes(bytes)))
    };
    let (width, height) = (at(16)?, at(20)?);
    let channels = match head.get(25)? {
        0 | 3 => 1,
        4 => 2,
        2 => 3,
        _ => 4,
    };
    let row = (width * channels * u64::from(*head.get(24)?)).div_ceil(8) + 1;
    Some(height.saturating_mul(row))
}

/// Whether the deflated `entry` is to be copied to a file before it is
/// decoded: a picture that holds a window of its own (a PNG of more than
/// 32 KiB of rows) or a long JPEG would hold the reader's beside it, 46 KiB
/// more. Its first bytes are inflated to tell, then the reader's window is
/// given back.
fn through_file(storage: &dyn Storage, archive: &Archive, entry: &Entry) -> bool {
    let mut through = false;
    let _ = archive.stream(storage, entry, &mut |head| {
        through = if head.starts_with(b"\x89PNG\r\n\x1a\n") {
            png_data(head).is_none_or(|data| data > HISTORY)
        } else {
            head.starts_with(&[0xff, 0xd8]) && u64::from(entry.size) > HISTORY
        };
        false
    });
    through
}

/// Decodes the image file `file` into the cache file `cache`, in colour
/// with `color`.
pub(crate) fn decode_file(
    storage: &dyn Storage,
    file: &str,
    cache: &str,
    fit: Fit,
    color: bool,
) -> Result<(), DocumentError> {
    let end = storage.size(file)?;
    decode_range(storage, file, 0, end, cache, fit, color)
}

/// Decodes the image in `offset..end` of `file` into `cache`.
pub(super) fn decode_range(
    storage: &dyn Storage,
    file: &str,
    offset: u64,
    end: u64,
    cache: &str,
    fit: Fit,
    color: bool,
) -> Result<(), DocumentError> {
    let mut source = StorageSource {
        storage,
        path: file,
        offset,
        end,
    };
    decode_source(storage, &mut source, cache, fit, color).map_err(image_error)
}

/// Decodes the image `source` gives into `cache`; nothing is left of
/// `cache` if it fails.
fn decode_source(
    storage: &dyn Storage,
    source: &mut dyn paperpaw_sdk::image::Source,
    cache: &str,
    fit: Fit,
    color: bool,
) -> Result<(), paperpaw_sdk::image::ImageError> {
    use paperpaw_sdk::image::{ColorWriter, Format, GrayWriter, ImageError, decode};

    let mut head = [0u8; 8];
    let mut len = 0;
    while len < head.len() {
        match source.read(&mut head[len..])? {
            0 => break,
            n => len += n,
        }
    }
    let result = match Format::detect(&head[..len]) {
        Some(format) => {
            let mut source = Headed {
                head,
                len,
                at: 0,
                rest: source,
            };
            if color {
                let mut writer = ColorWriter::new(storage, cache);
                decode(format, &mut source, fit, &mut writer).and_then(|()| writer.finish())
            } else {
                let mut writer = GrayWriter::new(storage, cache);
                decode(format, &mut source, fit, &mut writer).and_then(|()| writer.finish())
            }
        }
        None => Err(ImageError::Unsupported("image format")),
    };
    if result.is_err() {
        let _ = storage.remove(cache);
    }
    result
}

pub(super) fn image_error(e: paperpaw_sdk::image::ImageError) -> DocumentError {
    use paperpaw_sdk::image::ImageError;
    match e {
        ImageError::Io => DocumentError::Storage(paperpaw_sdk::StorageError::Io),
        ImageError::OutOfMemory => DocumentError::OutOfMemory,
        e => DocumentError::Malformed(alloc::borrow::Cow::Owned(alloc::format!("{e}"))),
    }
}
