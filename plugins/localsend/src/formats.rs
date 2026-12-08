//! Which received files are books: those whose name ends in an extension a
//! format of the device reads (`core.document` `formats`), as the transfer
//! page decides it. The library's import takes any file, so the plugin must
//! tell books from the rest itself.
use alloc::{string::String, vec::Vec};
use paperpaw_sdk::{
    files::has_extension,
    native::{
        Error, Host,
        document::{Documents, FormatCursor},
    },
};
use paperpaw_ui_kit::{
    mem::{SERVICE_BUFFER, buffer},
    text::copy,
};

/// Pages of formats read at most, and extensions kept at most.
const MOST_PAGES: usize = 8;
const MOST_EXTENSIONS: usize = 128;

/// The extensions the formats of the device read, each once; empty where the
/// formats cannot be asked (every file is then a file, not a book).
///
/// # Errors
/// `NoMemory`.
pub fn book_extensions(host: &Host<'_>) -> Result<Vec<String>, Error> {
    let documents = match Documents::open(host) {
        Ok(documents) => documents,
        Err(Error::NoMemory) => return Err(Error::NoMemory),
        Err(_) => return Ok(Vec::new()),
    };
    let read = read_extensions(host, &documents);
    let released = documents.release(host);
    let found = read?;
    released?;
    Ok(found)
}

fn read_extensions(host: &Host<'_>, documents: &Documents) -> Result<Vec<String>, Error> {
    let (mut input, mut out) = (buffer(256)?, buffer(SERVICE_BUFFER)?);
    let mut found: Vec<String> = Vec::new();
    let mut cursor = FormatCursor::start();
    for _ in 0..MOST_PAGES {
        let page = match documents.formats(host, cursor, &mut input, &mut out) {
            Ok(page) => page,
            Err(Error::NoMemory) => return Err(Error::NoMemory),
            Err(_) => return Ok(Vec::new()),
        };
        for format in page.rows() {
            for extension in format.extensions() {
                if found.len() < MOST_EXTENSIONS && !found.iter().any(|known| known == extension) {
                    found.try_reserve(1).map_err(|_| Error::NoMemory)?;
                    found.push(copy(extension)?);
                }
            }
        }
        match page.end().next() {
            Some(next) => cursor = next,
            None => break,
        }
    }
    Ok(found)
}

/// Whether `name` ends in one of `extensions`.
#[must_use]
pub fn is_book(name: &str, extensions: &[String]) -> bool {
    extensions
        .iter()
        .any(|extension| has_extension(name, extension))
}

#[cfg(test)]
mod tests {
    use super::is_book;
    use alloc::string::ToString;

    #[test]
    fn a_book_ends_in_a_format_extension() {
        let formats = ["epub".to_string(), "cbz".to_string()];
        assert!(is_book("A Tale.EPUB", &formats));
        assert!(is_book("comic.cbz", &formats));
        assert!(!is_book("photo.jpg", &formats));
        assert!(!is_book("comic.cbz", &[]));
    }
}
