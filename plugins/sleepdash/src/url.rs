//! The address of the picture: the server's `/sleep.png` with the token, the
//! place and the units as its query (the Worker's contract; the device does
//! not decode its `/sleep.bmp`).
use alloc::string::String;
use core::fmt::Write;

/// What the request is made of, from the settings.
#[derive(Debug, Clone, Copy, Default)]
pub struct Query<'a> {
    /// The server, e.g. `https://sleepdash.example.workers.dev` (a path of
    /// its own and a trailing `/` are kept; `/sleep.png` is added).
    pub server: &'a str,
    pub token: &'a str,
    /// Empty: the server's own place.
    pub latitude: &'a str,
    pub longitude: &'a str,
    /// `us` or `metric`.
    pub units: &'a str,
}

/// The URL to fetch, or `None` with no server set.
#[must_use]
pub fn picture_url(q: &Query<'_>) -> Option<String> {
    let server = q.server.trim().trim_end_matches('/');
    if server.is_empty() {
        return None;
    }
    let mut url = String::new();
    url.push_str(server);
    url.push_str("/sleep.png");
    let mut first = true;
    for (key, value) in [
        ("token", q.token),
        ("latitude", q.latitude),
        ("longitude", q.longitude),
        ("units", q.units),
    ] {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        url.push(if first { '?' } else { '&' });
        first = false;
        url.push_str(key);
        url.push('=');
        encode(&mut url, value);
    }
    Some(url)
}

/// Percent-encodes all but the unreserved characters of RFC 3986.
fn encode(out: &mut String, value: &str) {
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            // Writing to a `String` cannot fail.
            write!(out, "%{byte:02X}").ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_has_what_is_set_encoded() {
        let q = Query {
            server: " https://dash.example.dev/ ",
            token: "a b&c",
            latitude: "47.6",
            longitude: "-122.3",
            units: "us",
        };
        assert_eq!(
            picture_url(&q).as_deref(),
            Some(
                "https://dash.example.dev/sleep.png?token=a%20b%26c&latitude=47.6&longitude=-122.3&units=us"
            )
        );
    }

    #[test]
    fn empty_values_are_left_out_and_no_server_is_no_url() {
        let q = Query {
            server: "http://x",
            units: "metric",
            ..Query::default()
        };
        assert_eq!(
            picture_url(&q).as_deref(),
            Some("http://x/sleep.png?units=metric")
        );
        assert_eq!(picture_url(&Query::default()), None);
    }
}
