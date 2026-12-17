//! The address bar's logic, without widgets: what typed text means, what the bar shows for
//! a tab, and which suggestions it offers.
//!
//! **What the bar shows is the shell's record only (I3).** [`AddressView::of`] reads the
//! tab's navigation record and cover, never an engine's word:
//! - the address is the **committed** one. A typed address, an agent's or a restore stays
//!   [`AddressView::pending`] (a hint, never the address) until its commit applies;
//! - the secure state comes from the record ([`crate::NavRecord::secure`]): https, no
//!   insecure content, no failed load since; never from anything the host says is secure;
//! - an `error` commit is an opaque document: its address is shown under no origin and
//!   never secure ([`Security::Opaque`]);
//! - a new address is never shown over pixels the shell has not confirmed: from a commit
//!   until its paint the tab is covered, and the view says so ([`AddressView::covered`]),
//!   so the front end draws the cover under the new address, never the old page;
//! - while the user edits, the bar shows the user's text for **that tab** only
//!   ([`Omnibox`]); switching tabs or a commit in another tab never carries it over.
//!
//! **Typed text** ([`interpret`]) is an address only when it is one the shell would show as
//! committed (`http`, `https`, `about:blank`), or a host name that clearly is one; anything
//! else is a search with the provider from the settings. `javascript:`, `data:` and other
//! schemes are never loaded from the bar: they become a search for the text. Text that
//! would hand the search provider something private is neither loaded nor searched
//! ([`Interpretation::Refused`]): an address with a user name and password, a local path
//! or a `file:` address, and `ftp:`-like addresses of other protocols. Text after a
//! leading `?` is always a search: the user asked for one.

use std::ops::Range;

use crate::core::{Tab, TabId};
use crate::origin;
use crate::settings::SearchProvider;
use crate::tab::Panel;

/// What typed text means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Interpretation {
    /// Load this address (canonical, as the shell would show it committed).
    Address(String),
    /// Search for the text: the provider's address for it.
    Search { query: String, address: String },
    /// Neither loaded nor searched; the front end says why (review finding 4).
    Refused(Refused),
}

/// Why typed text is neither loaded nor sent to the search provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// An address with a user name and password (`https://user:pw@host/`, `user:pw@host`).
    Credentials,
    /// A local path or a `file:` address.
    LocalFile,
    /// An address of a protocol the bar does not load (`ftp:`, `sftp:`, `smb:`, …).
    Protocol,
}

/// Schemes of addresses that name files or servers the bar does not load.
const OTHER_PROTOCOLS: [&str; 16] = [
    "ftp", "ftps", "sftp", "scp", "smb", "cifs", "afp", "nfs", "ssh", "rsync", "tftp", "webdav", "davs", "s3", "vnc",
    "file",
];

/// Schemes whose opaque part is a mail, chat or phone address, not user info, and search
/// operators of that form (`from:sam@example.org`).
const ADDRESS_SCHEMES: [&str; 12] =
    ["mailto", "from", "to", "cc", "bcc", "xmpp", "sip", "sips", "im", "tel", "sms", "news"];

/// Top directories that make a whole input led by `/` a local path with two segments
/// (`/etc/hosts`, `/Users/alice`); other slash-led inputs are paths only with three
/// segments or a file name (`/data/a/b`, `/a/b.pdf`), so `/r/rust` searches. All of them
/// only without spaces, except under [`USER_ROOTS`].
const PATH_ROOTS: [&str; 19] = [
    "users",
    "home",
    "etc",
    "var",
    "tmp",
    "private",
    "volumes",
    "opt",
    "mnt",
    "media",
    "root",
    "srv",
    "usr",
    "library",
    "system",
    "applications",
    "dev",
    "proc",
    "run",
];

/// Top directories that hold a user's files: a whole input under them is a path even with
/// spaces in it (`/Users/alice/My File.pdf`). Under the system directories a space means a
/// sentence that starts with a path (`/usr/bin/ld: cannot find -lssl`, re-check 2b).
const USER_ROOTS: [&str; 6] = ["users", "home", "volumes", "mnt", "media", "root"];

/// Whether `text` would hand the search provider a password or a file of the user's
/// (review finding 4 and its re-checks; the design the integration lead decided):
/// - **Credentials, anywhere:** a word that parses as an absolute address (WHATWG, the
///   `url` crate) with a user name or password, or as a scheme-less `host[:port]/…` the
///   bar would load whose user info holds a `:`. The parser's authority decides, not the
///   last `@` of the word: `widget@1.2.3` in a path or `?email=sam@example.org` is not
///   user info. An address with user info and no host yet (`https://alice:pw@`), and an
///   address cut by a tab, newline or zero-width character, count too. An e-mail address
///   (`sam@example.org`) searches.
/// - **Local files, only as the whole input** (after one layer of quotes): a `file:`
///   address (also inside `view-source:`, `blob:`, `jar:`), a drive (`C:\…`, `c:/…`), a
///   backslash path (`\\nas\…`, `\Users\…\…`), `//host/share`, a `~` path, `./` and
///   `../`, an absolute path. A path inside a longer search searches
///   (`how to edit /etc/hosts`, `src/main.rs`), and so does a sentence that starts with a
///   system path or a `~/` path (`/usr/bin/ld: cannot find -lssl`, `~/.ssh/config
///   example`): spaces only under [`USER_ROOTS`] or in `~/…` ending in a file name.
/// - **Other protocols, only as the whole input:** `ftp://`, `smb://`, `sftp://` and the
///   like, with the `//` (`s3:GetObject`, `ssh:notty` search; with credentials anywhere,
///   they are credentials).
fn refused(text: &str) -> Option<Refused> {
    let text = normalized(text);
    // Words as typed, and words as an address parser reads them (tab, newline and other
    // control characters removed, so `https://alice:pw\n@host` is one address).
    let joined: String = text.chars().filter(|c| !c.is_control()).collect();
    for word in text.split_whitespace().chain(joined.split(' ').filter(|w| !w.is_empty())) {
        if has_credentials(word) {
            return Some(Refused::Credentials);
        }
    }
    whole_input_refused(joined.trim())
}

/// The candidates in `word` that may be an address: the word without one layer of quotes
/// or brackets, and every `scheme://` inside it (`url=https://…`, `blob:https://…`), also
/// from a web scheme at the end of a longer run (`-xhttp://…`).
///
/// Linear in the word (re-check 2b, problem 1): an embedded candidate reaches only to the
/// end of its authority (the first `/`, `?` or `#` after the slashes), the only part that
/// can hold user info, so no byte is parsed for more than two candidates.
fn has_credentials(word: &str) -> bool {
    let bare = unwrapped(word);
    if address_credentials(bare) {
        return true;
    }
    let mut at = 0;
    while let Some(found) = word[at..].find("://") {
        let end = at + found;
        // The scheme starts after the last character that cannot be in one (any width).
        let start = word[..end]
            .char_indices()
            .rev()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || "+-.".contains(*c)))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let authority = end + 3 + word[end + 3..].find(['/', '?', '#']).unwrap_or(word.len() - end - 3);
        if start < end && address_credentials(&word[start..authority]) {
            return true;
        }
        // A web scheme glued to an option, a number or a date (`-xhttp://…`, `1.https://…`,
        // `2026-12-11https://…`; re-check 2b, problem 2): also from the longest such suffix.
        let run = word[start..end].to_ascii_lowercase();
        if let Some(scheme) = ["https", "http", "wss", "ws", "ftp"].iter().find(|s| run.ends_with(*s)) {
            if scheme.len() < run.len() && address_credentials(&word[end - scheme.len()..authority]) {
                return true;
            }
        }
        at = end + 3;
    }
    false
}

/// Whether `candidate` is an address with user info.
fn address_credentials(candidate: &str) -> bool {
    let Some((scheme, after)) = candidate.split_once(':') else { return false };
    let is_scheme = scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    if is_scheme {
        if let Some(url) = parsed(candidate) {
            if !url.username().is_empty() || url.password().is_some() {
                return true;
            }
            // `file:hunter2@intranet.test` is no file address: the user `file` (below).
            let file_word = url.scheme() == "file" && !file_path_follows(after);
            if !file_word && (url.has_host() || !url.cannot_be_a_base()) {
                return false;
            }
            // An opaque address of a scheme that takes a mail or chat address
            // (`mailto:sam@example.org`, the search operator `from:sam@…`) has no user info.
            // Any other may still be a scheme-less `name:secret@host` (below): to a parser
            // `alice:hunter2@intranet.test` is the opaque address `hunter2@…` of `alice:`.
            if ADDRESS_SCHEMES.contains(&url.scheme()) {
                return false;
            }
        } else {
            // The parser refused it (no host yet, a host it does not take): read the
            // authority as the parser would for an address with slashes or a web scheme.
            let special = ["http", "https", "ws", "wss", "ftp", "file"].contains(&scheme.to_ascii_lowercase().as_str());
            let rest = after.trim_start_matches(['/', '\\']);
            if special || rest.len() < after.len() {
                let authority = &rest[..rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())];
                if authority.rsplit_once('@').is_some_and(|(userinfo, _)| !userinfo.is_empty()) {
                    return true;
                }
                return false;
            }
        }
    }
    // Scheme-less: `name:secret@host[:port]/…` the bar would load, also after `//` (an
    // e-mail address has no `:` in its user info and searches).
    let candidate = candidate.trim_start_matches(['/', '\\']);
    let authority = &candidate[..candidate.find(['/', '\\', '?', '#']).unwrap_or(candidate.len())];
    let Some((userinfo, host)) = authority.rsplit_once('@') else { return false };
    if !userinfo.contains(':') {
        return false;
    }
    if host.is_empty() {
        // `alice:pw@` with nothing after it yet.
        return true;
    }
    match parsed(&format!("http://{candidate}")) {
        Some(url) => url.password().is_some() && url.host_str().is_some_and(host_loads),
        // A host the ASCII-only parser does not take (`bücher.test`): judged by its form.
        None => host_loads(host.split(':').next().unwrap_or(host)),
    }
}

/// The WHATWG parse of `text`, lowercased, for ASCII text without a `%` in its authority.
/// With IDNA off (`idna_adapter` 1.0, no ICU4X) the parser takes no non-ASCII host;
/// non-ASCII text takes the parser-equivalent reading of its authority instead. The
/// adapter has one debug assertion (no ASCII capital in a host it maps): lowercasing does
/// not keep it away, because the parser decodes a percent-encoded capital (`%41`) after
/// that, so text with a `%` before its path is not parsed either and takes the same
/// fallback reading of the authority (re-check 2b, problem 1). Case changes nothing the
/// check reads (whether there is a user name, a password, a host).
fn parsed(text: &str) -> Option<url::Url> {
    if !text.is_ascii() {
        return None;
    }
    let after_scheme = text.split_once(':').map_or(text, |(_, rest)| rest).trim_start_matches(['/', '\\']);
    let authority = &after_scheme[..after_scheme.find(['/', '\\', '?', '#']).unwrap_or(after_scheme.len())];
    if authority.contains('%') {
        return None;
    }
    url::Url::parse(&text.to_ascii_lowercase()).ok()
}

/// A host the bar would load without a scheme: a domain, `localhost`, an IP address.
fn host_loads(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || is_ipv4(&host)
        || host.starts_with('[')
        || looks_like_domain(&host)
        || (host.contains('.') && !host.is_ascii())
}

/// Whether the whole input (after one layer of quotes) is a local path or an address of a
/// protocol the bar does not load.
fn whole_input_refused(input: &str) -> Option<Refused> {
    let input = unwrapped(input).trim();
    let lower = input.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(inner) =
        rest.strip_prefix("view-source:").or_else(|| rest.strip_prefix("blob:")).or_else(|| rest.strip_prefix("jar:"))
    {
        rest = inner;
    }
    // `scheme://…`, and `file:` before a path, a drive or a file name (`file:tax-2026.pdf`);
    // `ftp: command not found`, `s3:GetObject`, `ssh:notty`, `file:line macro rust` search
    // (re-check 2b).
    if let Some((scheme, tail)) = rest.split_once(':') {
        let file_name = tail.split_whitespace().next().is_some_and(has_extension);
        if scheme == "file" && (file_path_follows(tail) || file_name) {
            return Some(Refused::LocalFile);
        }
        if scheme != "file" && OTHER_PROTOCOLS.contains(&scheme) && tail.len() > 2 && tail.starts_with("//") {
            return Some(Refused::Protocol);
        }
    }
    let spaces = input.contains(char::is_whitespace);
    let first = input.split(char::is_whitespace).next().unwrap_or("");
    let bytes = input.as_bytes();
    let after = |n: usize| input[n..].chars().next().is_some_and(|c| !c.is_whitespace());
    // A drive: `C:\Users…`, `c:/…` (`C:\ drive full` searches).
    if bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        && after(3)
    {
        return Some(Refused::LocalFile);
    }
    // Backslash paths: `\\nas\share`, `\Users\alice\…` (`\frac latex` searches).
    if (input.starts_with("\\\\") && after(2)) || (input.starts_with('\\') && first.matches('\\').count() >= 2) {
        return Some(Refused::LocalFile);
    }
    // Relative: `./a`, `../a`, `.\a` as the whole input (`./configure: …` searches).
    if !spaces && ["./", "../", ".\\", "..\\"].iter().any(|p| input.starts_with(p) && input.len() > p.len()) {
        return Some(Refused::LocalFile);
    }
    // `~`, `~/…` and `~user/…` without spaces (`~30km/h in mph` searches), and `~/…`
    // with spaces when it ends in a file name and no other path follows
    // (`~/Documents/tax 2026.pdf`; `~/.ssh/config example`, `~/.bashrc vs ~/.bash_profile`
    // search).
    let home = input.starts_with("~/") || input.starts_with("~\\");
    let one_file = || {
        let name = input.rsplit(['/', '\\']).next().unwrap_or("");
        has_extension(name) && !input.split_whitespace().skip(1).any(|w| w.starts_with(['~', '/', '\\']))
    };
    if input == "~"
        || (!spaces && (home || (input.starts_with('~') && input.contains('/'))))
        || (spaces && home && one_file())
    {
        return Some(Refused::LocalFile);
    }
    // `//host/share/…` (`// @ts-ignore` searches).
    if let Some(unc) = input.strip_prefix("//") {
        if !spaces && unc.split('/').filter(|s| !s.is_empty()).count() >= 2 {
            return Some(Refused::LocalFile);
        }
        return None;
    }
    // Absolute paths.
    if let Some(path) = input.strip_prefix('/') {
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let root = segments.first().map(|s| s.to_ascii_lowercase()).unwrap_or_default();
        let rooted = segments.len() >= 2
            && (USER_ROOTS.contains(&root.as_str()) || (!spaces && PATH_ROOTS.contains(&root.as_str())));
        let plain = !spaces
            && (segments.len() >= 3 || (segments.len() >= 2 && segments.last().is_some_and(|s| has_extension(s))));
        if after(1) && (rooted || plain) {
            return Some(Refused::LocalFile);
        }
    }
    None
}

/// After `file:`: a path (`/`, `\\`) or a drive (`C:`, `c|`), not a word (`file:line`).
fn file_path_follows(tail: &str) -> bool {
    let b = tail.as_bytes();
    tail.starts_with(['/', '\\']) || (b.len() >= 2 && b[0].is_ascii_alphabetic() && matches!(b[1], b':' | b'|'))
}

/// `name.ext`, an extension of 1 to 5 letters or digits with at least one letter.
fn has_extension(segment: &str) -> bool {
    segment.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && (1..=5).contains(&ext.len())
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            && ext.bytes().any(|b| b.is_ascii_alphabetic())
    })
}

/// Full-width ASCII forms and look-alike separators folded to ASCII, zero-width characters
/// removed, one layer of percent-encoding of `:` `@` `/` `\` `~` `.` and space decoded.
fn normalized(text: &str) -> String {
    let folded: String = text
        .chars()
        .filter(|c| !matches!(*c as u32, 0x200B..=0x200D | 0x2060 | 0xFEFF | 0x00AD))
        .map(|c| match c as u32 {
            0xFF01..=0xFF5E => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            0x3000 => ' ',
            0xFE55 | 0xFE13 => ':',
            0xFE6B => '@',
            0x2215 | 0x2044 | 0x29F8 => '/',
            0xFE68 | 0x29F9 => '\\',
            _ => c,
        })
        .collect();
    let mut out = String::with_capacity(folded.len());
    let mut rest = folded.as_str();
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 1..at + 3).map(str::to_ascii_lowercase);
        let decoded = match code.as_deref() {
            Some("3a") => Some(':'),
            Some("40") => Some('@'),
            Some("2f") => Some('/'),
            Some("5c") => Some('\\'),
            Some("7e") => Some('~'),
            Some("2e") => Some('.'),
            Some("20") => Some(' '),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[at + 3..];
            }
            None => {
                out.push('%');
                rest = &rest[at + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A word without one layer of quotes or brackets around it, nor a trailing `,` or `;`.
fn unwrapped(word: &str) -> &str {
    let word = word.trim_end_matches([',', ';']);
    for (open, close) in
        [('"', '"'), ('\'', '\''), ('<', '>'), ('(', ')'), ('[', ']'), ('{', '}'), ('`', '`'), ('“', '”'), ('‘', '’')]
    {
        if let Some(inner) = word.strip_prefix(open) {
            return inner.strip_suffix(close).unwrap_or(inner);
        }
    }
    word
}

/// Interprets text the user typed and confirmed. `None` for nothing to do (blank).
pub fn interpret(text: &str, search: &SearchProvider) -> Option<Interpretation> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let search_for = |q: &str| {
        let q = q.trim();
        (!q.is_empty()).then(|| Interpretation::Search { query: q.to_owned(), address: search.address(q) })
    };
    if let Some(rest) = text.strip_prefix('?') {
        return search_for(rest);
    }
    if let Some(why) = refused(text) {
        return Some(Interpretation::Refused(why));
    }
    if text.chars().any(char::is_whitespace) {
        return search_for(text);
    }
    match address_of(text) {
        Some(address) => Some(Interpretation::Address(address)),
        None => search_for(text),
    }
}

/// The canonical address typed `text` names, if it names one.
fn address_of(text: &str) -> Option<String> {
    if text.eq_ignore_ascii_case("about:blank") {
        return Some("about:blank".into());
    }
    let lower = text.to_ascii_lowercase();
    let (scheme, rest) = if lower.starts_with("https://") {
        (Some("https"), &text[8..])
    } else if lower.starts_with("http://") {
        (Some("http"), &text[7..])
    } else if text.contains("://") || has_other_scheme(text) {
        // javascript:, data:, file:, view-source:, chrome:, ftp://… never from the bar.
        return None;
    } else {
        (None, text)
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') || authority.is_empty() {
        return None;
    }
    let authority = authority.to_ascii_lowercase();
    let (host, port) = match authority.strip_prefix('[') {
        Some(_) => {
            let close = authority.find(']')?;
            (&authority[..=close], authority[close + 1..].strip_prefix(':'))
        }
        None => match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority.as_str(), None),
        },
    };
    let local = host == "localhost" || host.ends_with(".localhost") || is_ipv4(host) || host.starts_with('[');
    if scheme.is_none() && !local && !looks_like_domain(host) {
        return None;
    }
    // Without a scheme: https first, http for local addresses (no TLS on loopback fixtures).
    let scheme = scheme.unwrap_or(if local { "http" } else { "https" });
    let default_port = if scheme == "https" { "443" } else { "80" };
    let port = match port {
        None => String::new(),
        Some(p) if p == default_port => String::new(),
        Some(p) => format!(":{}", p.trim_start_matches('0')),
    };
    let tail = if tail.starts_with('/') { tail.to_owned() } else { format!("/{tail}") };
    let candidate = format!("{scheme}://{host}{port}{tail}");
    origin::parse(&candidate).filter(|a| a.display == candidate).map(|a| a.display)
}

fn has_other_scheme(text: &str) -> bool {
    match text.split_once(':') {
        Some((scheme, rest)) => {
            let is_scheme = !scheme.is_empty()
                && scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
            // `host:8080/x` is a host and port, not a scheme.
            let port_like = rest
                .split(['/', '?', '#'])
                .next()
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            is_scheme && !port_like
        }
        None => false,
    }
}

fn is_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u8>().is_ok())
}

/// `name.tld` with a top-level label of 2+ letters (punycode `xn--` too).
fn looks_like_domain(host: &str) -> bool {
    let Some((_, tld)) = host.rsplit_once('.') else { return false };
    let tld_ok = (tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())) || tld.starts_with("xn--");
    tld_ok && host.split('.').all(|l| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-'))
}

/// The secure state the bar shows, from the shell's record alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    /// No committed document (a new tab before its first commit, an unloaded tab).
    None,
    /// https, no insecure content, no failed load since the commit.
    Secure,
    /// http, or https that lost its secure state (insecure content, a failed navigation).
    NotSecure,
    /// An opaque document: an engine error page or `about:blank`. Its address is shown
    /// under no origin.
    Opaque,
}

/// What the address bar shows for a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressView {
    /// The text in the bar: the committed address, the user's edit, or (unloaded) the
    /// address the tab will load when selected.
    pub text: String,
    /// The part of `text` to emphasise: the host of the committed origin. `None` for an
    /// opaque document, an edit, or no document.
    pub emphasis: Option<Range<usize>>,
    pub security: Security,
    /// A navigation in progress (the shell's or the page's): a hint, never the address.
    pub pending: Option<String>,
    /// The content is covered (a commit whose document has not painted, a crash, a
    /// panel): draw the cover, never old pixels, under this address.
    pub covered: bool,
    /// The user is editing: `text` is theirs.
    pub editing: bool,
    /// The tab is not loaded (discarded, from session restore, waiting after a restart):
    /// `text` is the saved address. A newer request waiting for the
    /// previous host to exit is shown separately in `pending`.
    pub unloaded: bool,
}

impl AddressView {
    /// The view of `tab` from the shell's record.
    pub fn of(tab: &Tab) -> AddressView {
        let nav = &tab.nav;
        let unloaded = tab.binding.is_none() && matches!(tab.panel, Some(Panel::Unloaded));
        let pending = nav.pending().map(|p| shown_pending(&p.url)).or_else(|| nav.page_pending().map(str::to_owned));
        if nav.generation() == 0 || tab.binding.is_none() && unloaded {
            let text = if unloaded { tab.resume_url() } else { nav.first_page_retry() }.unwrap_or_default().to_owned();
            return AddressView {
                text,
                emphasis: None,
                security: Security::None,
                pending: if unloaded { None } else { pending },
                covered: true,
                editing: false,
                unloaded,
            };
        }
        let opaque = nav.origin() == "null";
        let security = if opaque {
            Security::Opaque
        } else if nav.secure() {
            Security::Secure
        } else {
            Security::NotSecure
        };
        let emphasis = if opaque { None } else { host_range(nav.url()) };
        AddressView {
            text: nav.url().to_owned(),
            emphasis,
            security,
            pending,
            covered: tab.cover.covered() || tab.panel.is_some(),
            editing: false,
            unloaded: false,
        }
    }
}

/// A pending address as a hint: its display form if the shell can parse it, else escaped.
pub(crate) fn shown_pending(url: &str) -> String {
    origin::parse(url).map_or_else(|| url.chars().filter(|c| !c.is_control()).collect(), |a| a.display)
}

/// The byte range of the host in a canonical display address (`scheme://host[:port]/…`).
fn host_range(display: &str) -> Option<Range<usize>> {
    let start = display.find("://")? + 3;
    let rest = &display[start..];
    let end = if rest.starts_with('[') { rest.find(']')? + 1 } else { rest.find([':', '/']).unwrap_or(rest.len()) };
    Some(start..start + end)
}

/// Where a suggestion comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuggestionKind {
    /// Switch to this open tab (same identity only).
    OpenTab(TabId),
    History,
    /// Search for the typed text.
    Search,
    /// The typed text is an address: go there.
    Address,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub kind: SuggestionKind,
    /// What loads (or the tab's committed address).
    pub url: String,
    pub title: String,
}

/// Merges the bar's suggestions for `text`: what the text means first, then open tabs of
/// `identity` whose committed address or title matches, then history (already of that
/// identity), without duplicates, at most `limit`.
pub fn suggestions<'a>(
    text: &str,
    identity: u32,
    open_tabs: impl Iterator<Item = &'a Tab>,
    history: &[crate::history::Suggestion],
    search: &SearchProvider,
    limit: usize,
) -> Vec<Suggestion> {
    let mut out: Vec<Suggestion> = Vec::new();
    let needle = text.trim().to_lowercase();
    if needle.is_empty() || limit == 0 {
        return out;
    }
    match interpret(text, search) {
        Some(Interpretation::Address(url)) => {
            out.push(Suggestion { kind: SuggestionKind::Address, title: String::new(), url })
        }
        Some(Interpretation::Search { query, address }) => {
            out.push(Suggestion { kind: SuggestionKind::Search, title: query, url: address })
        }
        Some(Interpretation::Refused(_)) | None => {}
    }
    for tab in open_tabs {
        // I2: another identity's tabs are not this identity's to offer.
        if tab.slot.identity != identity || tab.nav.generation() == 0 || tab.nav.origin() == "null" {
            continue;
        }
        let url = tab.nav.url();
        if url.to_lowercase().contains(&needle) || tab.title.to_lowercase().contains(&needle) {
            out.push(Suggestion {
                kind: SuggestionKind::OpenTab(tab.id),
                url: url.to_owned(),
                title: tab.title.clone(),
            });
        }
    }
    for h in history {
        if out.iter().any(|s| s.url == h.url && s.kind != SuggestionKind::Search) {
            continue;
        }
        out.push(Suggestion { kind: SuggestionKind::History, url: h.url.clone(), title: h.title.clone() });
    }
    out.truncate(limit);
    out
}

/// The bar's edit state across tabs: the user's text belongs to the tab it was typed in.
#[derive(Clone, Debug, Default)]
pub struct Omnibox {
    editing: Option<(TabId, String)>,
}

impl Omnibox {
    /// The user typed in the bar while `tab` was selected.
    pub fn edit(&mut self, tab: TabId, text: &str) {
        self.editing = Some((tab, text.to_owned()));
    }

    /// Escape, focus lost, a tab switch, or the edit was submitted: the bar shows the
    /// record again.
    pub fn revert(&mut self) {
        self.editing = None;
    }

    /// The view of `tab`, with the user's text over it while they edit that tab.
    pub fn view(&self, tab: &Tab) -> AddressView {
        let mut view = AddressView::of(tab);
        if let Some((editing, text)) = &self.editing {
            if *editing == tab.id {
                view.text = text.clone();
                view.emphasis = None;
                view.editing = true;
            }
        }
        view
    }

    /// The user confirmed the edit of `tab`: what to do. The edit ends either way; the bar
    /// shows the committed address (and the navigation as pending) until the commit.
    pub fn submit(&mut self, tab: TabId, search: &SearchProvider) -> Option<Interpretation> {
        let (editing, text) = self.editing.take()?;
        if editing != tab {
            return None;
        }
        let what = interpret(&text, search);
        if matches!(what, Some(Interpretation::Refused(_))) {
            // The text stays in the bar for the user to change.
            self.editing = Some((editing, text));
        }
        what
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    fn i(text: &str) -> Option<Interpretation> {
        interpret(text, &Settings::default().search)
    }
    fn addr(text: &str) -> Option<String> {
        match i(text) {
            Some(Interpretation::Address(a)) => Some(a),
            _ => None,
        }
    }

    #[test]
    fn addresses_are_recognised_and_made_canonical() {
        assert_eq!(addr("example.com").as_deref(), Some("https://example.com/"));
        assert_eq!(addr("Example.COM/Path?q=A").as_deref(), Some("https://example.com/Path?q=A"));
        assert_eq!(addr("HTTP://a.test:80/x").as_deref(), Some("http://a.test/x"));
        assert_eq!(addr("https://a.test:8443").as_deref(), Some("https://a.test:8443/"));
        assert_eq!(addr("localhost:3000").as_deref(), Some("http://localhost:3000/"));
        assert_eq!(addr("app.localhost/x").as_deref(), Some("http://app.localhost/x"));
        assert_eq!(addr("127.0.0.1:8080/a").as_deref(), Some("http://127.0.0.1:8080/a"));
        assert_eq!(addr("[::1]:8080").as_deref(), Some("http://[::1]:8080/"));
        assert_eq!(addr("xn--bcher-kva.test").as_deref(), Some("https://xn--bcher-kva.test/"));
        // An address ending in a file name is an address, not a local path.
        assert_eq!(addr("example.com/files/report.pdf").as_deref(), Some("https://example.com/files/report.pdf"));
        assert_eq!(addr("https://a.test/doc.pdf").as_deref(), Some("https://a.test/doc.pdf"));
        assert_eq!(addr("about:blank").as_deref(), Some("about:blank"));
    }

    #[test]
    fn everything_else_is_a_search_never_a_load() {
        for text in [
            "javascript:alert(1)",
            "data:text/html,<b>x</b>",
            "view-source:https://a.test/",
            "chrome://settings",
            "how are you",
            "rust",
            "a.b1",
            "a.test@evil.test",
            "alice@example.com",
            "?example.com",
            "1.2.3",
        ] {
            assert!(matches!(i(text), Some(Interpretation::Search { .. })), "{text}: {:?}", i(text));
        }
        assert_eq!(i("   "), None);
        assert_eq!(i("?"), None);
        // A search the user asked for with `?` stays one.
        assert!(matches!(i("?/etc/passwd"), Some(Interpretation::Search { .. })));
        let Some(Interpretation::Search { query, address }) = i("? example.com ") else { panic!() };
        assert_eq!((query.as_str(), address.as_str()), ("example.com", "https://duckduckgo.com/?q=example.com"));
    }

    /// Text that would hand the search provider a password or a file of the user's is
    /// neither loaded nor searched (review finding 4).
    #[test]
    fn private_text_is_refused_not_searched() {
        for (text, why) in [
            ("https://user:pw@a.test/", Refused::Credentials),
            ("HTTP://user@a.test/", Refused::Credentials),
            ("user:pw@a.test", Refused::Credentials),
            ("user:pw@a.test/x y", Refused::Credentials),
            ("ftp://user:pw@a.test/", Refused::Credentials),
            ("file:///etc/passwd", Refused::LocalFile),
            ("File:///Users/me/my file.pdf", Refused::LocalFile),
            ("/etc/passwd", Refused::LocalFile),
            ("~/notes.txt", Refused::LocalFile),
            ("./a", Refused::LocalFile),
            ("C:\\Users\\me", Refused::LocalFile),
            ("c:/Users/me", Refused::LocalFile),
            ("\\\\server\\share", Refused::LocalFile),
            ("//evil.test/x", Refused::LocalFile),
            ("ftp://a.test/", Refused::Protocol),
            ("smb://nas.local/share", Refused::Protocol),
        ] {
            assert_eq!(i(text), Some(Interpretation::Refused(why)), "{text}");
        }
    }

    #[test]
    fn the_host_is_emphasised() {
        let d = "https://a.b.test:8080/x";
        assert_eq!(&d[host_range(d).unwrap()], "a.b.test");
        let d = "http://[::1]:80/";
        assert_eq!(&d[host_range(d).unwrap()], "[::1]");
        let d = "https://a.test/";
        assert_eq!(&d[host_range(d).unwrap()], "a.test");
    }
}
