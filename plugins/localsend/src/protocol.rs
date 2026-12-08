//! LocalSend protocol v2 as a receiver, without I/O: the routes it answers,
//! the offer a sender makes (`prepare-upload`), the one session it holds and
//! the JSON it says about itself (`register`, `info`, the announcement).
//!
//! The rules follow the protocol's README (v2.2) and what
//! `localsend-lite.koplugin` does as a receiver: one session at a time (a
//! second sender gets 409 while one is asked or receiving), the reader asks
//! the user before anything is received, files come by id and token.
use alloc::{string::String, vec::Vec};
use core::fmt::Write;
use paperpaw_sdk::native::Error;
use paperpaw_ui_kit::json;

/// The protocol version said about itself (`major.minor`).
pub const VERSION: &str = "2.2";
/// LocalSend's port, for HTTP(S) and the announcements.
pub const PORT: u16 = 53317;
/// The paths' common start.
const PREFIX: &str = "/api/localsend/v2/";
/// The most files of one offer.
pub const MOST_FILES: usize = 64;
/// The longest offer read (its previews may be long).
pub const MOST_OFFER_BYTES: usize = 256 * 1024;
/// A session nobody sends to for this long ends, so another sender may come.
pub const IDLE_MS: u64 = 5 * 60 * 1000;
/// An offer the user leaves unanswered this long is declined (the host ends
/// the request at 120 s itself).
pub const ASK_MS: u64 = 110 * 1000;

/// What a request asks.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// `GET info` (debugging, and older senders).
    Info,
    /// `POST register`: a sender that heard the announcement.
    Register,
    /// `POST prepare-upload`.
    Prepare,
    /// `POST upload` with its three parameters.
    Upload {
        session: String,
        file: String,
        token: String,
    },
    /// `POST upload` without them.
    UploadMissing,
    /// `POST cancel`.
    Cancel { session: String },
    /// Anything else (404).
    Unknown,
}

/// The route of `method` and `target` (a path with its query).
///
/// # Errors
/// `NoMemory`.
pub fn route(method: &str, target: &str) -> Result<Route, Error> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let Some(name) = path.strip_prefix(PREFIX) else {
        return Ok(Route::Unknown);
    };
    let get = method.eq_ignore_ascii_case("GET");
    let post = method.eq_ignore_ascii_case("POST");
    Ok(match name.trim_end_matches('/') {
        "info" if get || post => Route::Info,
        "register" if post => Route::Register,
        "prepare-upload" if post => Route::Prepare,
        "upload" if post => {
            match (
                param(query, "sessionId")?,
                param(query, "fileId")?,
                param(query, "token")?,
            ) {
                (Some(session), Some(file), Some(token)) => Route::Upload {
                    session,
                    file,
                    token,
                },
                _ => Route::UploadMissing,
            }
        }
        "cancel" if post => Route::Cancel {
            session: param(query, "sessionId")?.unwrap_or_default(),
        },
        _ => Route::Unknown,
    })
}

/// The query parameter `key`, percent-decoded; `None` where absent or empty.
fn param(query: &str, key: &str) -> Result<Option<String>, Error> {
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name == key && !value.is_empty() {
            let value =
                paperpaw_sdk::web::try_percent_decode(value).map_err(|_| Error::NoMemory)?;
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// What this reader says about itself.
#[derive(Debug)]
pub struct Me<'a> {
    /// The name shown on the sender.
    pub alias: &'a str,
    /// Random over HTTP, the certificate's SHA-256 over HTTPS.
    pub fingerprint: &'a str,
    /// The port it serves on.
    pub port: u16,
    /// Whether it serves HTTPS.
    pub https: bool,
}

/// The JSON of `me`: for `register` and `info` (`announce` `None`) or an
/// announcement.
///
/// # Errors
/// `NoMemory`.
pub fn me_json(me: &Me<'_>, announce: Option<bool>) -> Result<String, Error> {
    let mut out = String::new();
    out.try_reserve(256 + me.alias.len() + me.fingerprint.len())
        .map_err(|_| Error::NoMemory)?;
    out.push_str("{\"alias\":");
    push_string(&mut out, me.alias)?;
    out.push_str(",\"version\":\"");
    out.push_str(VERSION);
    out.push_str("\",\"deviceModel\":\"PaperPaw\",\"deviceType\":\"mobile\",\"fingerprint\":");
    push_string(&mut out, me.fingerprint)?;
    write!(
        out,
        ",\"port\":{},\"protocol\":\"{}\",\"download\":false",
        me.port,
        if me.https { "https" } else { "http" }
    )
    .map_err(|_| Error::NoMemory)?;
    if let Some(announce) = announce {
        write!(out, ",\"announce\":{announce}").map_err(|_| Error::NoMemory)?;
    }
    out.push('}');
    Ok(out)
}

/// `text` as a JSON string literal, appended.
fn push_string(out: &mut String, text: &str) -> Result<(), Error> {
    out.try_reserve(text.len() + 2)
        .map_err(|_| Error::NoMemory)?;
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                write!(out, "\\u{:04x}", c as u32).map_err(|_| Error::NoMemory)?;
            }
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(())
}

/// A file a sender offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offered {
    /// The sender's id for it.
    pub id: String,
    /// The name it is kept under: its last path part, made safe for the card.
    pub name: String,
    /// Its bytes, as the sender says.
    pub size: u64,
    /// Its SHA-256 in lowercase hex, where the sender gave one.
    pub sha256: Option<String>,
}

/// What a sender offers: who it is and its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The sender's alias (`info.alias`), or empty.
    pub sender: String,
    pub files: Vec<Offered>,
}

impl Offer {
    /// The bytes of all files.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }
}

/// The offer in the body of `prepare-upload`; `None` where it is malformed,
/// has no files or more than [`MOST_FILES`] (400). Text-only messages (a
/// file with a preview and type `text/plain` but no name to keep) are files
/// like any other.
///
/// # Errors
/// `NoMemory`.
pub fn offer(body: &str) -> Result<Option<Offer>, Error> {
    let sender = match json::raw_member(body, "info") {
        Some(info) => json::string_member(info, "alias")?.unwrap_or_default(),
        None => String::new(),
    };
    let Some(files) = json::raw_member(body, "files") else {
        return Ok(None);
    };
    let mut out = Vec::new();
    let mut malformed = false;
    let complete = members(files, &mut |_, value| {
        if out.len() >= MOST_FILES {
            malformed = true;
            return Ok(());
        }
        let id = json::string_member(value, "id")?;
        let name = json::string_member(value, "fileName")?;
        let size = json::raw_member(value, "size").and_then(|size| size.parse::<u64>().ok());
        let (Some(id), Some(name), Some(size)) = (id, name, size) else {
            malformed = true;
            return Ok(());
        };
        let Some(name) = safe_name(&name)? else {
            malformed = true;
            return Ok(());
        };
        let sha256 = json::string_member(value, "sha256")?
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|hash| hash.to_ascii_lowercase());
        out.try_reserve(1).map_err(|_| Error::NoMemory)?;
        out.push(Offered {
            id,
            name,
            size,
            sha256,
        });
        Ok(())
    })?;
    if !complete || malformed || out.is_empty() {
        return Ok(None);
    }
    Ok(Some(Offer { sender, files: out }))
}

/// The name a sent file is kept under: the last part of its path (a folder
/// sent keeps no folders), made a name every card takes; `None` where none
/// is left.
///
/// # Errors
/// `NoMemory`.
pub fn safe_name(name: &str) -> Result<Option<String>, Error> {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    if matches!(last, "" | "." | "..") {
        return Ok(None);
    }
    paperpaw_sdk::web::try_clean_name(last, 120).map_err(|_| Error::NoMemory)
}

/// Gives each member (its raw name literal and raw value) of the object
/// `text` to `each`; false where the object is malformed.
fn members(
    text: &str,
    each: &mut dyn FnMut(&str, &str) -> Result<(), Error>,
) -> Result<bool, Error> {
    let bytes = text.as_bytes();
    let mut i = skip_space(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return Ok(false);
    }
    i = skip_space(bytes, i + 1);
    if bytes.get(i) == Some(&b'}') {
        return Ok(true);
    }
    loop {
        if bytes.get(i) != Some(&b'"') {
            return Ok(false);
        }
        let Some(name_end) = value_end(bytes, i) else {
            return Ok(false);
        };
        let name = &text[i..name_end];
        i = skip_space(bytes, name_end);
        if bytes.get(i) != Some(&b':') {
            return Ok(false);
        }
        let start = skip_space(bytes, i + 1);
        let Some(end) = value_end(bytes, start) else {
            return Ok(false);
        };
        each(name, &text[start..end])?;
        i = skip_space(bytes, end);
        match bytes.get(i) {
            Some(b',') => i = skip_space(bytes, i + 1),
            Some(b'}') => return Ok(true),
            _ => return Ok(false),
        }
    }
}

fn skip_space(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

/// The byte after the JSON value that starts at `start` (a string, an object,
/// an array or a bare literal); `None` where it is cut short.
fn value_end(bytes: &[u8], start: usize) -> Option<usize> {
    let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
    let mut i = start;
    while let Some(&b) = bytes.get(i) {
        if quoted {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => {
                    quoted = false;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                _ => {}
            }
        } else {
            match b {
                b'"' => quoted = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                b',' | b'}' | b']' if depth == 0 => return (i > start).then_some(i),
                _ => {}
            }
        }
        i += 1;
    }
    (depth == 0 && !quoted && i > start).then_some(i)
}

/// A file of the session, with the token that must come with it.
#[derive(Debug)]
pub struct Expected {
    pub file: Offered,
    pub token: String,
    /// Received and kept.
    pub done: bool,
}

/// An accepted offer, receiving.
#[derive(Debug)]
pub struct Session {
    pub id: String,
    pub sender: String,
    pub files: Vec<Expected>,
    /// When a request last came for it.
    pub last_ms: u64,
}

impl Session {
    /// The session for `offer`, with `id` and one token per file (as many as
    /// it has files).
    #[must_use]
    pub fn new(id: String, offer: Offer, tokens: Vec<String>, now_ms: u64) -> Self {
        let files = offer
            .files
            .into_iter()
            .zip(tokens)
            .map(|(file, token)| Expected {
                file,
                token,
                done: false,
            })
            .collect();
        Self {
            id,
            sender: offer.sender,
            files,
            last_ms: now_ms,
        }
    }

    /// The answer to `prepare-upload`: the session's id and each file's token.
    ///
    /// # Errors
    /// `NoMemory`.
    pub fn accepted_json(&self) -> Result<String, Error> {
        let mut out = String::new();
        out.try_reserve(64 + self.files.len() * 80)
            .map_err(|_| Error::NoMemory)?;
        out.push_str("{\"sessionId\":");
        push_string(&mut out, &self.id)?;
        out.push_str(",\"files\":{");
        for (index, expected) in self.files.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            push_string(&mut out, &expected.file.id)?;
            out.push(':');
            push_string(&mut out, &expected.token)?;
        }
        out.push_str("}}");
        Ok(out)
    }

    /// How many files have come.
    #[must_use]
    pub fn received(&self) -> usize {
        self.files.iter().filter(|file| file.done).count()
    }

    /// Whether every file has come.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.files.iter().all(|file| file.done)
    }
}

/// Where the receiver stands.
#[derive(Debug, Default)]
pub enum Phase {
    /// Nobody is sending.
    #[default]
    Idle,
    /// A sender's offer waits for the user's answer; `request` is the open
    /// `prepare-upload`, answered when the user chooses.
    Asking {
        request: u32,
        offer: Offer,
        since_ms: u64,
    },
    /// An accepted offer.
    Receiving(Session),
}

impl Phase {
    /// Whether another sender is held off now (409): an offer being asked,
    /// or a session that is not idle too long. A stale session ends here.
    pub fn busy(&mut self, now_ms: u64) -> bool {
        let stale = match self {
            Self::Idle => false,
            Self::Asking { since_ms, .. } => now_ms.saturating_sub(*since_ms) > ASK_MS,
            Self::Receiving(session) => now_ms.saturating_sub(session.last_ms) > IDLE_MS,
        };
        if stale {
            *self = Self::Idle;
        }
        !matches!(self, Self::Idle)
    }

    /// The status for an upload of `file` with `token` in `session` (200 to
    /// take it), and the file's index in the session.
    pub fn check_upload(
        &mut self,
        session: &str,
        file: &str,
        token: &str,
        now_ms: u64,
    ) -> Result<usize, u16> {
        let Self::Receiving(current) = self else {
            return Err(409);
        };
        if current.id != session {
            return Err(409);
        }
        let Some(index) = current.files.iter().position(|f| f.file.id == file) else {
            return Err(403);
        };
        let expected = &current.files[index];
        if !same(expected.token.as_bytes(), token.as_bytes()) {
            return Err(403);
        }
        if expected.done {
            return Err(409);
        }
        current.last_ms = now_ms;
        Ok(index)
    }

    /// A sender cancels `session` (or its offer still being asked, whose
    /// session has no id yet: any id). Whether it was this one's.
    pub fn cancel(&mut self, session: &str) -> bool {
        let ours = match self {
            Self::Idle => false,
            Self::Asking { .. } => true,
            Self::Receiving(current) => current.id == session,
        };
        if ours {
            *self = Self::Idle;
        }
        ours
    }
}

/// Compares in constant time for equal lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `bytes` as lowercase hex.
///
/// # Errors
/// `NoMemory`.
pub fn hex(bytes: &[u8]) -> Result<String, Error> {
    let mut out = String::new();
    out.try_reserve_exact(bytes.len() * 2)
        .map_err(|_| Error::NoMemory)?;
    for byte in bytes {
        write!(out, "{byte:02x}").map_err(|_| Error::NoMemory)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{string::ToString, vec};

    const OFFER: &str = r#"{"info":{"alias":"Nice \"Phone\"","version":"2.1","deviceModel":"Pixel","deviceType":"mobile","fingerprint":"abc","port":53317,"protocol":"https","download":false},
      "files":{"f1":{"id":"f1","fileName":"Books/A Tale.epub","size":12345,"fileType":"application/epub+zip","sha256":null,"preview":null,"metadata":{"modified":"2026-12-07T10:00:00Z"}},
               "f2":{"id":"f2","fileName":"comic.cbz","size":2048,"fileType":"application/vnd.comicbook+zip","sha256":"ABCDEF0123456789abcdef0123456789ABCDEF0123456789abcdef0123456789"}}}"#;

    #[test]
    fn routes_are_found_with_their_parameters() {
        assert_eq!(route("GET", "/api/localsend/v2/info").unwrap(), Route::Info);
        assert_eq!(
            route("GET", "/api/localsend/v2/info?fingerprint=x").unwrap(),
            Route::Info
        );
        assert_eq!(
            route("POST", "/api/localsend/v2/register").unwrap(),
            Route::Register
        );
        assert_eq!(
            route("POST", "/api/localsend/v2/prepare-upload?pin=1").unwrap(),
            Route::Prepare
        );
        assert_eq!(
            route(
                "POST",
                "/api/localsend/v2/upload?sessionId=s%201&fileId=f1&token=t"
            )
            .unwrap(),
            Route::Upload {
                session: "s 1".to_string(),
                file: "f1".to_string(),
                token: "t".to_string()
            }
        );
        assert_eq!(
            route("POST", "/api/localsend/v2/upload?sessionId=s&fileId=f1").unwrap(),
            Route::UploadMissing
        );
        assert_eq!(
            route("POST", "/api/localsend/v2/cancel?sessionId=s").unwrap(),
            Route::Cancel {
                session: "s".to_string()
            }
        );
        assert_eq!(
            route("GET", "/api/localsend/v2/upload").unwrap(),
            Route::Unknown
        );
        assert_eq!(route("GET", "/").unwrap(), Route::Unknown);
        assert_eq!(
            route("POST", "/api/localsend/v1/info").unwrap(),
            Route::Unknown
        );
    }

    #[test]
    fn an_offer_is_read_with_safe_names() {
        let offer = offer(OFFER).unwrap().unwrap();
        assert_eq!(offer.sender, "Nice \"Phone\"");
        assert_eq!(offer.files.len(), 2);
        assert_eq!(offer.files[0].id, "f1");
        assert_eq!(offer.files[0].name, "A Tale.epub");
        assert_eq!(offer.files[0].size, 12345);
        assert_eq!(offer.files[0].sha256, None);
        assert_eq!(offer.files[1].name, "comic.cbz");
        assert_eq!(
            offer.files[1].sha256.as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        assert_eq!(offer.bytes(), 12345 + 2048);
    }

    #[test]
    fn malformed_offers_are_refused() {
        for body in [
            "",
            "{}",
            r#"{"files":{}}"#,
            r#"{"files":{"a":{"id":"a","size":1}}}"#,
            r#"{"files":{"a":{"id":"a","fileName":"x","size":"1"}}}"#,
            r#"{"files":{"a":{"id":"a","fileName":"..","size":1}}}"#,
            r#"{"files":{"a":{"id":"a","fileName":"x","size":1}"#,
        ] {
            assert_eq!(offer(body).unwrap(), None, "{body}");
        }
    }

    #[test]
    fn names_lose_their_folders_and_unsafe_characters() {
        assert_eq!(safe_name("a/b/c.epub").unwrap().as_deref(), Some("c.epub"));
        assert_eq!(safe_name("..\\x.txt").unwrap().as_deref(), Some("x.txt"));
        assert_eq!(safe_name("dir/").unwrap(), None);
        assert_eq!(safe_name("..").unwrap(), None);
        assert!(
            !safe_name("a:b?.epub")
                .unwrap()
                .unwrap()
                .contains([':', '?'])
        );
    }

    #[test]
    fn me_is_said_as_json() {
        let me = Me {
            alias: "X4 \"Classic\"",
            fingerprint: "f00",
            port: 53318,
            https: false,
        };
        assert_eq!(
            me_json(&me, Some(true)).unwrap(),
            r#"{"alias":"X4 \"Classic\"","version":"2.2","deviceModel":"PaperPaw","deviceType":"mobile","fingerprint":"f00","port":53318,"protocol":"http","download":false,"announce":true}"#
        );
        assert!(!me_json(&me, None).unwrap().contains("announce"));
    }

    fn receiving(now: u64) -> Phase {
        let offer = offer(OFFER).unwrap().unwrap();
        let tokens = vec!["t1".to_string(), "t2".to_string()];
        Phase::Receiving(Session::new("s".to_string(), offer, tokens, now))
    }

    #[test]
    fn the_session_answers_with_its_tokens() {
        let Phase::Receiving(session) = receiving(0) else {
            unreachable!()
        };
        assert_eq!(
            session.accepted_json().unwrap(),
            r#"{"sessionId":"s","files":{"f1":"t1","f2":"t2"}}"#
        );
    }

    #[test]
    fn uploads_need_the_session_file_and_token() {
        let mut phase = receiving(0);
        assert_eq!(phase.check_upload("x", "f1", "t1", 1), Err(409));
        assert_eq!(phase.check_upload("s", "f9", "t1", 1), Err(403));
        assert_eq!(phase.check_upload("s", "f1", "t2", 1), Err(403));
        assert_eq!(phase.check_upload("s", "f1", "t1", 1), Ok(0));
        let Phase::Receiving(session) = &mut phase else {
            unreachable!()
        };
        session.files[0].done = true;
        assert!(!session.complete());
        assert_eq!(phase.check_upload("s", "f1", "t1", 2), Err(409));
        assert_eq!(Phase::Idle.check_upload("s", "f1", "t1", 2), Err(409));
    }

    #[test]
    fn one_sender_at_a_time_until_it_is_stale() {
        let mut phase = receiving(1000);
        assert!(phase.busy(1000 + IDLE_MS));
        assert!(!phase.busy(1001 + IDLE_MS));
        assert!(matches!(phase, Phase::Idle));
        let mut asking = Phase::Asking {
            request: 7,
            offer: offer(OFFER).unwrap().unwrap(),
            since_ms: 0,
        };
        assert!(asking.busy(ASK_MS));
        assert!(!asking.busy(ASK_MS + 1));
    }

    #[test]
    fn cancel_ends_only_its_own_session() {
        let mut phase = receiving(0);
        assert!(!phase.cancel("other"));
        assert!(phase.cancel("s"));
        assert!(matches!(phase, Phase::Idle));
    }

    #[test]
    fn hex_is_lowercase() {
        assert_eq!(hex(&[0, 0xab, 0x10]).unwrap(), "00ab10");
    }
}
