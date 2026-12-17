//! The shell derives a committed document's origin itself, from the committed address;
//! a host never sends an origin (I3).
//!
//! The parser is strict on purpose: it takes only the canonical form an engine commits
//! (the WHATWG serialisation of an `http`, `https` or `about:blank` address) and refuses
//! everything else rather than guessing. What it refuses is an address the shell will not
//! show as committed (`commit_url_not_allowed`, a fault of that tab).
//!
//! Accepted:
//! - `about:blank`, with or without a query or fragment (WHATWG: still `about:blank`). Its
//!   document **inherits** an origin from the document that created it, which only the
//!   shell's own records can name ([`Address::inherits`]); the parser gives `null`.
//! - `http://` / `https://`, an optional `userinfo@` (dropped from the shown address and
//!   the origin), a host of `[a-z0-9.-_]` (lowercase, as an engine serialises it; IDNs
//!   arrive as punycode) or a bracketed IPv6 literal of lowercase hex, an optional port
//!   that is not the scheme's default and has no leading zero, and a path starting with
//!   `/`.
//!
//! Every character is printable ASCII (0x21–0x7E). A backslash only in the query or the
//! fragment: WHATWG keeps one there as it is, and turns one before them into `/`, so an
//! engine never commits one in the authority or the path.

/// A committed address as the shell shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    /// `scheme://host[:port]`, or `null` for `about:blank`.
    pub origin: String,
    /// The address without its userinfo.
    pub display: String,
    pub https: bool,
    /// An `about:blank` document: its real origin is its creator's.
    pub inherits: bool,
}

/// An address the shell may load on the user's behalf from what it saved (a discarded
/// tab, a reload of an unbound tab, a session file, a restart): canonical `http`, `https`
/// or `about:blank`, within the contract's URL bound, as the shell shows it.
pub fn loadable(url: &str) -> bool {
    url.len() <= native_engine::schema::MAX_URL && parse(url).is_some_and(|a| a.display == url)
}

pub fn parse(url: &str) -> Option<Address> {
    if url.is_empty() || !url.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return None;
    }
    // A backslash only after the first `?` or `#`.
    let tail = url.find(['?', '#']).unwrap_or(url.len());
    if url[..tail].contains('\\') {
        return None;
    }
    if let Some(rest) = url.strip_prefix("about:blank") {
        if !(rest.is_empty() || rest.starts_with(['?', '#'])) {
            return None;
        }
        return Some(Address { origin: "null".into(), display: url.into(), https: false, inherits: true });
    }
    let (scheme, rest, https) = match url.strip_prefix("https://") {
        Some(rest) => ("https", rest, true),
        None => ("http", url.strip_prefix("http://")?, false),
    };
    // The authority ends at the path; a canonical address always has one.
    let end = rest.find(['/', '?', '#'])?;
    if rest.as_bytes()[end] != b'/' {
        return None;
    }
    let (authority, path) = rest.split_at(end);
    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    let (host, port) = split_port(host_port)?;
    if !valid_host(host) {
        return None;
    }
    let port = match port {
        None => None,
        Some(text) => {
            if text.is_empty() || text.len() > 5 || text.starts_with('0') || !text.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let value: u32 = text.parse().ok()?;
            if value > 65535 || value == if https { 443 } else { 80 } {
                return None;
            }
            Some(value)
        }
    };
    let origin = match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    Some(Address { display: format!("{origin}{path}"), origin, https, inherits: false })
}

fn split_port(host_port: &str) -> Option<(&str, Option<&str>)> {
    if host_port.starts_with('[') {
        let close = host_port.find(']')?;
        let (host, after) = host_port.split_at(close + 1);
        return match after {
            "" => Some((host, None)),
            _ => Some((host, Some(after.strip_prefix(':')?))),
        };
    }
    match host_port.split_once(':') {
        Some((host, port)) => Some((host, Some(port))),
        None => Some((host_port, None)),
    }
}

fn valid_host(host: &str) -> bool {
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return inner.contains(':')
            && inner.len() <= 39
            && inner.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b':' || b == b'.');
    }
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('.')
        && !host.contains("..")
        && host.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(url: &str) -> Option<String> {
        parse(url).map(|a| a.origin)
    }

    #[test]
    fn canonical_addresses_give_their_origin() {
        assert_eq!(origin("about:blank").as_deref(), Some("null"));
        assert_eq!(origin("https://a.test/").as_deref(), Some("https://a.test"));
        assert_eq!(origin("http://a.test:8080/x?y#z").as_deref(), Some("http://a.test:8080"));
        assert_eq!(origin("https://[::1]:8443/").as_deref(), Some("https://[::1]:8443"));
        assert_eq!(origin("https://xn--bcher-kva.test/").as_deref(), Some("https://xn--bcher-kva.test"));
        assert_eq!(origin("http://127.0.0.1/").as_deref(), Some("http://127.0.0.1"));
        // What WHATWG keeps as it is (checked against Node's URL by the review).
        assert_eq!(origin(r"https://a.test/?q=a\b").as_deref(), Some("https://a.test"));
        assert_eq!(origin(r"https://a.test/#c\d").as_deref(), Some("https://a.test"));
        assert_eq!(origin(r"https://a.test/p?q#f\").as_deref(), Some("https://a.test"));
        for blank in ["about:blank#x", "about:blank?x", r"about:blank#\"] {
            let a = parse(blank).unwrap();
            assert_eq!((a.origin.as_str(), a.display.as_str(), a.inherits), ("null", blank, true));
        }
        assert!(!parse("https://a.test/").unwrap().inherits);
        let a = parse("https://user:pw@a.test/p").unwrap();
        assert_eq!((a.origin.as_str(), a.display.as_str()), ("https://a.test", "https://a.test/p"));
        // The last @ ends the userinfo: the host is what follows it.
        assert_eq!(origin("https://good.test@evil.test/").as_deref(), Some("https://evil.test"));
    }

    #[test]
    fn everything_else_is_refused() {
        for url in [
            "",
            "about:srcdoc",
            "about:blankx",
            "about:blank/",
            "about:blank#\u{e9}",
            r"https://a.test\x/?q",
            r"https://a.test/p\q?x",
            r"http:\\a.test/",
            "javascript:alert(1)",
            "data:text/html,x",
            "file:///etc/passwd",
            "blob:https://a.test/1",
            "HTTPS://a.test/",
            "https://A.test/",
            "https://a.test",
            "https://a.test?q",
            "https://a.test#f",
            "https://a.test:443/",
            "http://a.test:80/",
            "https://a.test:0443/",
            "https://a.test:65536/",
            "https://a.test:/",
            "https://a.test:x/",
            "https:///",
            "https://.a.test/",
            "https://a..test/",
            "https://a test/",
            "https://a.test/\\x",
            "https://a.test\\@b.test/",
            "https://a%2etest/",
            "https://[::1/",
            "https://[g::1]/",
            "https://[]/",
            "https://a.test/\u{e9}",
            "https://a.test/\x00",
            "https://a.test/\x7f",
        ] {
            assert_eq!(parse(url), None, "{url:?}");
        }
    }
}
