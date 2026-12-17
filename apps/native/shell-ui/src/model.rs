//! What the window decides without a toolkit: the sidebar's easing, the omnibox menu's
//! cursor, who gets focus back when the menu closes, and frame statistics. GPUI draws from
//! it (`ui.rs`); the unit tests below run without GPUI.

use std::time::Instant;

/// Visual reference (Blitz's spacing and calm, M0 bake-off): an 8 pt grid, quiet greys,
/// one accent, generous row height.
pub mod layout {
    pub const WINDOW_W: f32 = 1280.0;
    pub const WINDOW_H: f32 = 800.0;
    /// The sidebar: a Zen-style vertical tab list with the address field. Hidden (Cmd-B),
    /// the page fills the window edge to edge and the sidebar comes back as an overlay from
    /// the left edge (pointer or keyboard), over the page, which keeps its size.
    pub const SIDEBAR_EXPANDED: f32 = 248.0;
    pub const SIDEBAR_MS: u64 = 220;
    /// The overlay's slide in and out.
    pub const PEEK_MS: u64 = 160;
    /// The left-edge strip that reveals the hidden sidebar.
    pub const EDGE_W: f32 = 6.0;
    /// The sidebar's top row: the traffic lights' room and Back, Forward, Reload.
    pub const TOP_ROW_H: f32 = 40.0;
    /// Room the macOS traffic lights take at the top left (windowed, not full screen).
    pub const TRAFFIC_LIGHTS_W: f32 = 78.0;
    /// Space around the page's card while the sidebar shows.
    pub const GUTTER: f32 = 8.0;
    /// The page card's corner radius while the sidebar shows (edge to edge: none).
    pub const CARD_RADIUS: f32 = 10.0;
    /// The floating address and search bar (Cmd-L, Cmd-T).
    pub const BAR_W: f32 = 680.0;
    pub const TAB_RADIUS: f32 = 9.;
    pub const TAB_TILE: f32 = 32.;
    pub const TAB_INSET: f32 = 2.;
    pub const TAB_ROW_H: f32 = TAB_TILE + 2. * TAB_INSET;
    pub const SUGGESTION_ROW_H: f32 = 40.0;
    pub const MAX_SUGGESTIONS: usize = 6;
    /// The engine view's size at start (logical px): the content area of the default
    /// window with the sidebar expanded.
    pub fn content_size() -> (u32, u32) {
        content_for(WINDOW_W, WINDOW_H, true)
    }

    /// The content area of a window of `w` x `h` (logical px) with the sidebar expanded or
    /// collapsed. The page follows it (contract §17a.1 size handshake).
    pub fn content_for(w: f32, h: f32, expanded: bool) -> (u32, u32) {
        if expanded {
            ((w - SIDEBAR_EXPANDED - GUTTER).max(1.0) as u32, (h - 2.0 * GUTTER).max(1.0) as u32)
        } else {
            (w.max(1.0) as u32, h.max(1.0) as u32)
        }
    }
}

/// Ease-out cubic: fast start, calm landing (the sidebar).
pub fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// A value moving from `from` to `to` over `ms`, eased.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anim {
    pub from: f32,
    pub to: f32,
    pub start_ns: u64,
    pub ms: u64,
}

impl Anim {
    pub fn still(v: f32) -> Anim {
        Anim { from: v, to: v, start_ns: 0, ms: 1 }
    }
    pub fn progress(&self, now_ns: u64) -> f32 {
        now_ns.saturating_sub(self.start_ns) as f32 / (self.ms.max(1) as f32 * 1e6)
    }
    pub fn value(&self, now_ns: u64) -> f32 {
        self.from + (self.to - self.from) * ease_out_cubic(self.progress(now_ns))
    }
    pub fn active(&self, now_ns: u64) -> bool {
        self.from != self.to && self.progress(now_ns) < 1.0
    }
    /// Retargets from wherever it is now (an interrupted animation never jumps).
    pub fn retarget(&mut self, to: f32, now_ns: u64, ms: u64) {
        *self = Anim { from: self.value(now_ns), to, start_ns: now_ns, ms };
    }
}

/// Nanoseconds since the first call (monotonic).
pub fn now_ns() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// The omnibox menu: open or closed, and which row the keyboard is on. `None`: the typed
/// text itself (Up from the first row goes back to it, as in other browsers).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Menu {
    pub open: bool,
    pub cursor: Option<usize>,
    pub len: usize,
}

impl Menu {
    pub fn show(&mut self, len: usize) {
        self.open = true;
        self.set_len(len);
    }
    pub fn close(&mut self) {
        *self = Menu::default();
    }
    pub fn set_len(&mut self, len: usize) {
        self.len = len;
        if self.cursor.is_some_and(|c| c >= len) {
            self.cursor = len.checked_sub(1);
        }
    }
    pub fn down(&mut self) {
        if self.len == 0 {
            return;
        }
        self.open = true;
        self.cursor = Some(match self.cursor {
            None => 0,
            Some(c) => (c + 1).min(self.len - 1),
        });
    }
    pub fn up(&mut self) {
        self.cursor = match self.cursor {
            None | Some(0) => None,
            Some(c) => Some(c - 1),
        };
    }
}

/// Who had focus when the omnibox opened, so Escape gives it back. A pure record: the UI
/// maps it to its focus handles, and falls back to the page when the owner is gone (a
/// closed tab).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    Page,
    SidebarTab(u64),
    SidebarToggle,
    /// The New tab button under the tab list.
    NewTabButton,
    /// The Settings button beside New tab.
    SettingsButton,
    /// The Settings dialog.
    Settings,
    /// Nothing in the window had focus.
    Nothing,
}

/// How the menu closed, and where focus goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Close {
    /// Escape or a click outside: the edit is reverted, focus goes back to its owner.
    Dismiss,
    /// A suggestion or the typed text was chosen: the tab navigates, focus goes to the page.
    Accept,
    /// Focus moved away (Tab, F6, a click on another control): it stays where it went.
    Blur,
}

/// Where focus goes when the menu closes with `how`, given the owner it had before.
pub fn focus_after(how: Close, before: Owner, owner_alive: bool) -> Option<Owner> {
    match how {
        Close::Accept => Some(Owner::Page),
        Close::Blur => None,
        Close::Dismiss => Some(match before {
            Owner::Nothing => Owner::Page,
            Owner::SidebarTab(_) if !owner_alive => Owner::Page,
            other => other,
        }),
    }
}

/// Keyboard regions in F6 order (as in other browsers: address bar, then the tab list,
/// then the page).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    Address,
    Sidebar,
    Page,
}

impl Region {
    pub fn next(self, back: bool) -> Region {
        use Region::*;
        match (self, back) {
            (Address, false) => Sidebar,
            (Sidebar, false) => Page,
            (Page, false) => Address,
            (Address, true) => Page,
            (Sidebar, true) => Address,
            (Page, true) => Sidebar,
        }
    }
}

/// Frame timestamps during animations, and what they say about dropped frames.
#[derive(Clone, Debug, Default)]
pub struct FrameLog {
    /// (start, end) of each animation, ns.
    pub windows: Vec<(u64, u64)>,
    /// Render timestamps while an animation ran, ns.
    pub frames: Vec<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrameReport {
    pub animations: usize,
    pub expected: u64,
    pub rendered: u64,
    pub dropped: u64,
    pub worst_gap_ms: f64,
}

impl FrameLog {
    /// Dropped frames at a display of `fps`: within each animation window, every gap of
    /// `n` refresh intervals between rendered frames counts `n - 1` (rounded), plus a late
    /// first frame.
    pub fn report(&self, fps: u32) -> FrameReport {
        let interval = 1e9 / fps.max(1) as f64;
        let mut r = FrameReport { animations: self.windows.len(), ..FrameReport::default() };
        for &(start, end) in &self.windows {
            let frames: Vec<u64> = self.frames.iter().copied().filter(|t| *t >= start && *t <= end).collect();
            r.expected += ((end - start) as f64 / interval).round() as u64;
            r.rendered += frames.len() as u64;
            let mut previous = start;
            for t in frames {
                let gap = (t - previous) as f64;
                r.worst_gap_ms = r.worst_gap_ms.max(gap / 1e6);
                let intervals = (gap / interval).round() as u64;
                r.dropped += intervals.saturating_sub(1);
                previous = t;
            }
        }
        r
    }
}

/// A page title as the window may show it: control, line, bidi and zero-width formatting
/// characters removed (a newline or a right-to-left override cannot rearrange or split what
/// the user reads), runs of whitespace collapsed, trimmed.
pub fn clean_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut space = false;
    for c in title.chars() {
        let invisible = matches!(c,
            '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{061C}' | '\u{FEFF}' | '\u{180E}');
        if invisible {
            continue;
        }
        if c.is_control() || c.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(c);
    }
    out
}

/// Characters a person does not see, or sees as nothing: Unicode's default-ignorable code
/// points (soft hyphen, zero-width and joiner characters, bidi controls, variation
/// selectors, fillers, tags) and blank glyphs (the blank braille pattern).
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
        | '\u{2800}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF0}'..='\u{FFF8}'
        | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}')
        || c.is_control()
}

/// Separators that read as `.`, `/`, `:` or `-` in an address and that NFKC leaves alone.
fn separator(c: char) -> char {
    match c {
        '\u{3002}' | '\u{FF61}' | '\u{2E3C}' | '\u{FE12}' | '\u{00B7}' | '\u{2219}' | '\u{22C5}' => '.',
        '\\' | '\u{2044}' | '\u{2215}' | '\u{29F8}' | '\u{27CB}' => '/',
        '\u{2236}' | '\u{A789}' | '\u{05C3}' | '\u{0589}' | '\u{02D0}' => ':',
        '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{FE63}' => '-',
        c => c,
    }
}

/// What a person reads in a title, as address syntax: NFKC (full-width and other
/// compatibility forms to their plain letters), invisible characters dropped, lookalike
/// separators mapped, lower case, outer spaces trimmed.
pub fn address_form(title: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let folded: String = title.nfkc().filter(|c| !invisible(*c)).map(separator).collect();
    // NFKC can produce new separators (`．` to `.`) and the mapping new compositions; one
    // more pass settles both.
    let folded: String = folded.nfkc().filter(|c| !invisible(*c)).map(separator).collect();
    folded.trim().to_lowercase()
}

/// Schemes whose address has no `//`: a title starting with one of these reads as an address.
const OPAQUE_SCHEMES: [&str; 8] = ["about", "data", "javascript", "blob", "view-source", "mailto", "file", "filesystem"];

/// Whether a title reads as an address: after [`address_form`], one word that is a URL
/// (a scheme with `/` after it, or a known opaque scheme), or a host, IP address or
/// host:port with an optional user and path, as the `url` crate parses hosts. Such a title
/// never names a page: the window shows the committed record's host instead.
pub fn looks_like_address(title: &str) -> bool {
    let t = address_form(title);
    if t.is_empty() || t.contains(char::is_whitespace) {
        return false;
    }
    // A scheme: `https:/x`, `https:\\x` (now `https://x`), `http:x.test`, `about:blank`.
    let mut rest = t.as_str();
    if let Some((scheme, after)) = t.split_once(':') {
        let is_scheme = scheme.len() >= 2
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        let port = after.split(['/', '?', '#']).next().unwrap_or("");
        let port_like = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
        if is_scheme && !port_like {
            if after.starts_with('/') || OPAQUE_SCHEMES.contains(&scheme) {
                return true;
            }
            rest = after; // `http:alice.test`: the host follows
        }
    }
    let rest = rest.trim_start_matches('/');
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    is_host_port(host_port)
}

/// `host`, `host:port`, `[v6]` or `[v6]:port`, with a host a person reads as one.
fn is_host_port(text: &str) -> bool {
    let (host, port) = if let Some(inner) = text.strip_prefix('[') {
        match inner.split_once(']') {
            Some((v6, after)) => (format!("[{v6}]"), after.strip_prefix(':')),
            None => return false,
        }
    } else {
        match text.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h.to_owned(), Some(p)),
            Some(_) => return text.parse::<std::net::Ipv6Addr>().is_ok(), // a bare IPv6 address
            None => (text.to_owned(), None),
        }
    };
    if let Some(p) = port
        && !(!p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let host = host.strip_suffix('.').unwrap_or(&host); // a fully qualified name
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    // Dotted quads only: the URL parser also takes `3.14` as an IPv4 address, a person does not.
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() == 4 && labels.iter().all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit())) {
        return host.parse::<std::net::Ipv4Addr>().is_ok();
    }
    if host.starts_with('[') {
        return matches!(url::Host::parse(host), Ok(url::Host::Ipv6(_)));
    }
    // A domain: two or more labels, the last a name (2+ letters, or punycode).
    let tld = labels.last().copied().unwrap_or("");
    let tld_ok = (tld.chars().count() >= 2 && tld.chars().all(char::is_alphabetic)) || tld.starts_with("xn--");
    let labels_ok = labels.iter().all(|l| !l.is_empty() && l.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_'));
    if labels.len() < 2 || !tld_ok || !labels_ok {
        return false;
    }
    // ASCII names go through the URL host parser (non-ASCII ones are names to a person all
    // the same; this crate's IDNA is ASCII-only).
    !host.is_ascii() || matches!(url::Host::parse(host), Ok(url::Host::Domain(_)))
}

/// The name the window shows for a page: its cleaned title, unless that is empty or reads as
/// an address, then `fallback` (the host of its committed address).
pub fn page_name(title: &str, fallback: &str) -> String {
    let t = clean_title(title);
    if t.is_empty() || looks_like_address(&t) { fallback.to_owned() } else { t }
}

/// Where a dragged tab lands for a pointer at `fraction` across the page (0 left edge, 1
/// right edge): the left or right 40 %. The band between them is neutral, a release there
/// changes nothing.
pub fn drop_side(fraction: f32) -> Option<usize> {
    if !(0.0..=1.0).contains(&fraction) {
        None
    } else if fraction < 0.4 {
        Some(0)
    } else if fraction > 0.6 {
        Some(1)
    } else {
        None
    }
}

#[test]
fn drop_side_has_a_neutral_band_and_no_zone_outside_the_page() {
    assert_eq!(drop_side(0.0), Some(0));
    assert_eq!(drop_side(0.39), Some(0));
    assert_eq!(drop_side(0.4), None);
    assert_eq!(drop_side(0.5), None);
    assert_eq!(drop_side(0.6), None);
    assert_eq!(drop_side(0.61), Some(1));
    assert_eq!(drop_side(1.0), Some(1));
    assert_eq!(drop_side(-0.01), None);
    assert_eq!(drop_side(1.01), None);
    assert_eq!(drop_side(f32::NAN), None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_starts_fast_lands_calm_and_is_monotonic() {
        assert_eq!(ease_out_cubic(0.0), 0.0);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert!(ease_out_cubic(0.25) > 0.5, "ease-out: more than half way at a quarter");
        let mut last = 0.0;
        for i in 0..=100 {
            let v = ease_out_cubic(i as f32 / 100.0);
            assert!(v >= last);
            last = v;
        }
        assert_eq!(ease_out_cubic(2.0), 1.0);
    }

    #[test]
    fn an_interrupted_animation_never_jumps() {
        let ms = layout::SIDEBAR_MS;
        let mut a = Anim::still(1.0);
        a.retarget(0.0, 0, ms);
        let mid = a.value(ms * 1_000_000 / 3);
        a.retarget(1.0, ms * 1_000_000 / 3, ms);
        assert!((a.value(ms * 1_000_000 / 3) - mid).abs() < 1e-6);
        assert!(!a.active(ms * 1_000_000 / 3 + ms * 1_000_000));
        assert_eq!(a.value(10 * ms * 1_000_000), 1.0);
    }

    #[test]
    fn menu_cursor_moves_within_the_rows_and_up_returns_to_the_text() {
        let mut m = Menu::default();
        m.show(3);
        assert_eq!(m.cursor, None);
        m.down();
        m.down();
        m.down();
        m.down();
        assert_eq!(m.cursor, Some(2));
        m.up();
        assert_eq!(m.cursor, Some(1));
        m.set_len(1);
        assert_eq!(m.cursor, Some(0));
        m.up();
        assert_eq!(m.cursor, None);
        m.up();
        assert_eq!(m.cursor, None);
        m.set_len(0);
        m.down();
        assert_eq!(m.cursor, None);
        m.close();
        assert!(!m.open);
    }

    #[test]
    fn focus_goes_back_to_its_owner_on_dismiss_and_to_the_page_on_accept() {
        for before in [Owner::Page, Owner::SidebarTab(3), Owner::SidebarToggle, Owner::NewTabButton, Owner::Nothing] {
            assert_eq!(focus_after(Close::Accept, before, true), Some(Owner::Page));
            assert_eq!(focus_after(Close::Blur, before, true), None);
        }
        assert_eq!(focus_after(Close::Dismiss, Owner::SidebarTab(3), true), Some(Owner::SidebarTab(3)));
        assert_eq!(focus_after(Close::Dismiss, Owner::SidebarTab(3), false), Some(Owner::Page));
        assert_eq!(focus_after(Close::Dismiss, Owner::SidebarToggle, true), Some(Owner::SidebarToggle));
        assert_eq!(focus_after(Close::Dismiss, Owner::NewTabButton, true), Some(Owner::NewTabButton));
        assert_eq!(focus_after(Close::Dismiss, Owner::Nothing, true), Some(Owner::Page));
        assert_eq!(focus_after(Close::Dismiss, Owner::Page, true), Some(Owner::Page));
    }

    #[test]
    fn f6_cycles_the_three_regions_both_ways() {
        let mut r = Region::Address;
        for _ in 0..3 {
            r = r.next(false);
        }
        assert_eq!(r, Region::Address);
        assert_eq!(Region::Address.next(true), Region::Page);
        assert_eq!(Region::Page.next(true).next(true), Region::Address);
    }

    #[test]
    fn dropped_frames_count_missed_refreshes() {
        let i = 1_000_000_000 / 60;
        let mut log = FrameLog::default();
        log.windows.push((0, 10 * i));
        // Frames at every refresh except 4 and 5 (one gap of 3 intervals: 2 dropped).
        log.frames = (1..=10).filter(|n| *n != 4 && *n != 5).map(|n| n * i).collect();
        let r = log.report(60);
        assert_eq!(r.expected, 10);
        assert_eq!(r.rendered, 8);
        assert_eq!(r.dropped, 2);
        assert!((r.worst_gap_ms - 50.0).abs() < 0.1);
    }

    #[test]
    fn titles_lose_controls_and_bidi_and_never_pose_as_addresses() {
        assert_eq!(clean_title("Bank\u{202e}tset.ecila//:sptth\nSecure"), "Banktset.ecila//:sptth Secure");
        assert_eq!(clean_title("  Inbox\t(1)\u{200b} "), "Inbox (1)");
        assert!(looks_like_address("https://alice.test/"));
        assert!(looks_like_address("alice.test"));
        assert!(looks_like_address("www.bank.test/login"));
        assert!(looks_like_address("alice:pw@bank.test"));
        assert!(!looks_like_address("Recipe: lemon pasta"));
        assert!(!looks_like_address("Inbox (1)"));
        assert!(!looks_like_address("v1.2"));
        assert_eq!(page_name("https://alice.test/", "bob.test"), "bob.test");
        assert_eq!(page_name("\u{202e}", "bob.test"), "bob.test");
        assert_eq!(page_name("Garden notes", "alice.test"), "Garden notes");
    }

    /// Fix round 2 (re-check r4): titles that are another site's address, in the forms a
    /// person still reads as one, and titles that are names.
    #[test]
    fn address_lookalikes_are_addresses_and_names_are_not() {
        let addresses = [
            // the re-check's eight
            "alice.test.",
            "192.168.1.1",
            "localhost:8080",
            "alice\u{ad}.test",
            "alice.test\u{2800}",
            "https:/alice.test/login",
            "https:\\\\alice.test",
            "alice\u{ff0e}test",
            // more
            "ALICE.TEST",
            "\u{ff48}\u{ff54}\u{ff54}\u{ff50}\u{ff53}\u{ff1a}\u{ff0f}\u{ff0f}alice.test", // full-width https://
            "alice\u{3002}test",
            "alice\u{200b}.test",
            "alice\u{2060}.\u{fe0f}test",
            "\u{2800}alice.test\u{3164}",
            "alice\u{2024}test",
            "alice.test\u{2215}login",
            "127.0.0.1:3000",
            "[::1]",
            "[::1]:8080",
            "::1",
            "user@alice.test",
            "alice:pw@bank.test",
            "xn--bcher-kva.test",
            "b\u{fc}cher.test",
            "alice.test/",
            "http:alice.test",
            "about:blank",
            "javascript:alert(1)",
            "www.bank.test/login",
            "dev.localhost",
            "\u{1d41a}\u{1d425}\u{1d422}\u{1d41c}\u{1d41e}.test", // mathematical bold alice
        ];
        for a in addresses {
            assert!(looks_like_address(a), "{a:?} ({:?}) reads as an address", address_form(a));
            assert_eq!(page_name(a, "bob.test"), "bob.test", "{a:?}");
        }
        let names = [
            "Inbox (1)",
            "Recipe: lemon pasta",
            "Garden notes",
            "title 2",
            "v1.2",
            "v1.2.3",
            "3.14",
            "2026.12",
            "e.g.",
            "Note:todo",
            "alice.test | Sign in", // a name with a host in it: shown, cleaned
            "Trail map",
            "\u{1f512} Secure",
        ];
        for n in names {
            assert!(!looks_like_address(n), "{n:?} ({:?}) is a name", address_form(n));
        }
    }
}
