//! The control channel's host → shell events: one JSON object per line, every field of
//! every event checked for its type and bounds before anything else sees it.
//!
//! Provisional schema `axio-control/1` for M1 item 1 (contract §4, §7.4; the adopted
//! control-channel schema is item 7, contract §20.6 and §20.14). Engine-neutral: nothing
//! names Gecko, Chromium or WebKit.
//!
//! **Strict and canonical, like the surface wire codec (§5.1).** A line is refused
//! (`malformed_event:<why>`, which ends the host) when it is not one JSON object, holds a
//! key twice, names no known event, misses a field, has a field of the wrong JSON type
//! (`1` for a boolean, `1.0` or `1e0` for an integer, a string for a number), a number out
//! of its range, a string longer than its bound (UTF-16 units), an enum string outside its
//! set, or **any field the event does not have**. An honest host never sends such a line,
//! whatever its pages do, so these are host faults.
//!
//! **A page's own strings never end a host (§7.4).** Titles, console lines, dialog texts,
//! file names and addresses are chosen by pages, and an honest host passes them on:
//! - a lone UTF-16 surrogate (`\ud83d`, which JavaScript strings hold and `JSON.stringify`
//!   writes) is replaced with U+FFFD in every string before the line is checked;
//! - display-only text over its bound (title, console line) is cut to the bound, at a
//!   character boundary;
//! - text the user decides on in a prompt (a dialog's message, a download's file name) is
//!   never cut: over its bound the request becomes [`RequestDetail::Unshowable`], which
//!   the shell refuses without UI. That one request is refused; its tab and host go on.
//!   A file name holding U+FFFD (a lone surrogate the page chose) is unshowable too: the
//!   shell would show a name that is not the one the host saves under;
//! - a page's address over [`MAX_URL`] turns the event into [`Event::TabFault`]: it ends
//!   that tab only.
//!
//! Every event is in one class of contract §7.4 ([`Class`]). None is fatal by rate.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;

/// The protocol version a host's `hello` must name.
pub const PROTOCOL: u64 = 1;
/// Integers are at most 2^53 (exact in every JSON implementation).
pub const MAX_INT: u64 = 1 << 53;
/// An address, as committed or shown: at most 8 KiB (§7.4 rule 7).
pub const MAX_URL: usize = 8192;
/// A title: at most 1,024 UTF-16 units (§7.4 rule 7).
pub const MAX_TITLE: usize = 1024;
/// A console line: at most 4 KiB (§7.4, bounded log).
pub const MAX_CONSOLE: usize = 4096;

/// What a host's `hello` says. Only `token`, `pid` and `protocol` are checked as facts (by
/// the channel); the rest is the host's claim, compared with the pin and the shell's
/// policy, and never trusted for security (the sandbox is asked of the kernel).
#[derive(Clone, Debug, PartialEq)]
pub struct Hello {
    pub token: String,
    pub pid: u64,
    pub protocol: u64,
    pub engine: String,
    pub build_id: String,
    pub test_hooks: bool,
    /// The host can load a `restore` without a gesture and not as typed (§15.5).
    pub restore_full: bool,
    pub presentation: Presentation,
    /// The host's own word on its sandbox: reported, never used.
    pub sandboxed: Option<bool>,
}

/// How the engine's pixels reach the window (contract §2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presentation {
    /// Registered frames on the surface channel (§6, §7).
    Frames,
    /// A published layer tree (§17a).
    RemoteLayer,
}

impl Presentation {
    pub fn name(self) -> &'static str {
        match self {
            Presentation::Frames => "frames",
            Presentation::RemoteLayer => "remote_layer",
        }
    }
}

/// The focused field's mode (§11).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TextMode {
    None,
    Text,
    Password,
    Number,
    Email,
    Url,
    Tel,
    Search,
}

/// Latest-state kinds of the control channel (§7.4): only the newest value per kind and
/// target matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LatestKind {
    Title,
    PageMenu,
    Favicon,
    HistoryState,
    ZoomState,
    /// Same-document commit: the address changes, the document and origin do not.
    Url,
    Security,
    Loading,
    TextInput,
    /// A page's own navigation start (informational).
    NavStart,
    Notice(NoticeKind),
    /// A target's lifecycle state and what keeps it awake (contract §21.9).
    Lifecycle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NoticeKind {
    BlockedPopup,
    ExternalProtocol,
}

/// Page-driven request kinds (§7.4): one pending per kind and target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RequestKind {
    Permission,
    Dialog,
    Download,
    NewWindow,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RequestDetail {
    Permission {
        name: String,
    },
    Dialog {
        kind: String,
        message: String,
    },
    Download {
        filename: String,
        url: String,
    },
    NewWindow {
        url: String,
        user_gesture: bool,
    },
    /// The request cannot be shown as the host sent it (a file name or message over its
    /// bound): the shell refuses it without UI. `reason` says why, for the log.
    Unshowable {
        reason: String,
    },
}

/// A hidden target's state (contract §21.9): `Running` is shown; `Background` is hidden and
/// running, throttled by its engine; `Frozen` runs nothing until thawed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LifeState {
    Running,
    Background,
    Frozen,
}

impl LifeState {
    pub fn name(self) -> &'static str {
        match self {
            LifeState::Running => "running",
            LifeState::Background => "background",
            LifeState::Frozen => "frozen",
        }
    }
}

/// Why a target must not be frozen (contract §21.9, the mandatory reasons a host reports).
/// `Loading` is the only one the shell bounds in time; every other one holds for as long as
/// the host reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Awake {
    /// Audible media or a running AudioContext.
    Audio,
    /// Camera, microphone or screen capture.
    Capture,
    /// An open WebSocket, WebRTC connection (or a connection the host cannot tell apart).
    Connection,
    /// A request in flight that the engine's freeze would end (engines whose freeze kills
    /// loads report a document load as this, not as `Loading`).
    Request,
    /// A question to the user is pending: permission, download, file chooser, dialog.
    Question,
    /// The document is loading (bounded by the shell, §21.9 item 4).
    Loading,
    /// A worker the engine's freeze does not stop runs for the page (a SharedWorker, a
    /// service worker busy for it): freezing the page would report `frozen` while its work
    /// runs on (recheck finding 4).
    Worker,
    /// Another page of the same origin waits for a Web Lock or an IndexedDB open that this
    /// one may hold: frozen, it would never let go (recheck 2, finding 3).
    SharedState,
}

pub const AWAKE: [(&str, Awake); 8] = [
    ("audio", Awake::Audio),
    ("capture", Awake::Capture),
    ("connection", Awake::Connection),
    ("request", Awake::Request),
    ("question", Awake::Question),
    ("loading", Awake::Loading),
    ("worker", Awake::Worker),
    ("shared_state", Awake::SharedState),
];

impl Awake {
    pub fn name(self) -> &'static str {
        AWAKE.iter().find(|(_, a)| *a == self).map(|(n, _)| *n).unwrap_or("?")
    }
}

/// Why a host did not freeze a target it was asked to (contract §21.9 item 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FreezeRefusal {
    /// One of the target's awake reasons (listed in the same event).
    Awake,
    /// The host cannot freeze, or cannot see every mandatory reason (`freezable: false`).
    Unsupported,
    /// Shown, closing or not committed: nothing to freeze now.
    NotHidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleLevel {
    Debug,
    Info,
    Warn,
    Error,
}

/// Why a shell navigation ended without a document (`nav_fail.reason`, §21.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavFailReason {
    /// A reload of a form's result: the host never sends the form again; the document and
    /// its history entry stay. A shell UI to confirm a resubmit is open (§21.8).
    ResubmitRequired,
}

/// A validated host event.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Hello(Hello),
    Heartbeat {
        n: u64,
    },
    /// The host refuses to go on.
    Fatal {
        reason: String,
    },
    /// The answer to the shell command with this id.
    Completed {
        id: u64,
        ok: bool,
        error: Option<String>,
    },
    /// Remote-layer mode: the published tree of a target (§17a), once per target.
    Layer {
        target: u64,
        context_id: u32,
        width: f64,
        height: f64,
        scale: f64,
    },
    /// Remote-layer mode (§17a.1 item 1): the size and scale `target`'s published tree has
    /// after the host applied the TARGET_CONFIG `config_seq` and its engine presented at
    /// that size. Of the target, not of a document: no generation, not held at a commit.
    LayerConfig {
        target: u64,
        config_seq: u32,
        width: f64,
        height: f64,
        scale: f64,
    },
    Commit {
        target: u64,
        gen: u64,
        nav: u64,
        url: String,
        secure_content: bool,
        /// The engine's own error document for a failed load of `url`, with the engine's
        /// error code (contract §4): an opaque document whatever `url` says.
        error: Option<i32>,
    },
    /// The committed document has been presented (§16, §17a item 1).
    FirstPaint {
        target: u64,
        gen: u64,
    },
    Load {
        target: u64,
        gen: u64,
    },
    NavFail {
        target: u64,
        gen: u64,
        nav: u64,
        url: String,
        certificate: bool,
        cancelled: bool,
        /// Why the shell's navigation ended without a document, when the host says
        /// (§21.8): `resubmit_required`, a reload of a form's result that the host does not
        /// send again (the document stays).
        reason: Option<NavFailReason>,
    },
    NavStart {
        target: u64,
        gen: u64,
        nav: u64,
        url: String,
    },
    /// Context of a secondary click. No selected text or field contents.
    PageMenu {
        target: u64,
        gen: u64,
        link: String,
        selection: bool,
        editable: bool,
    },
    ZoomState { target: u64, gen: u64, percent: u16 },
    HistoryState {
        target: u64,
        gen: u64,
        back: bool,
        forward: bool,
    },
    Favicon {
        target: u64,
        gen: u64,
        bgra: Vec<u8>,
    },
    Title {
        target: u64,
        gen: u64,
        title: String,
    },
    Url {
        target: u64,
        gen: u64,
        url: String,
    },
    Security {
        target: u64,
        gen: u64,
        secure_content: bool,
    },
    Loading {
        target: u64,
        gen: u64,
        loading: bool,
        progress: f64,
    },
    TextInput {
        target: u64,
        gen: u64,
        mode: TextMode,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    Notice {
        target: u64,
        gen: u64,
        kind: NoticeKind,
        count: u64,
    },
    ContentCrash {
        target: u64,
        gen: u64,
    },
    ContentHang {
        target: u64,
        gen: u64,
        responsive: bool,
    },
    Request {
        target: u64,
        gen: u64,
        req: u64,
        kind: RequestKind,
        detail: RequestDetail,
    },
    Console {
        target: u64,
        gen: u64,
        level: ConsoleLevel,
        message: String,
    },
    /// The target's lifecycle (contract §21.9): its state, what keeps it awake, whether its
    /// host can freeze it at all, and, answering a `freeze` it did not do, why.
    Lifecycle {
        target: u64,
        gen: u64,
        state: LifeState,
        awake: Vec<Awake>,
        freezable: bool,
        refused: Option<FreezeRefusal>,
    },
    /// Not on the wire: a line about `target` that a page could have caused to be out of
    /// bounds (an address over [`MAX_URL`]). Ends that tab only.
    TabFault {
        target: u64,
        gen: u64,
        reason: String,
    },
}

/// The classes of contract §7.4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// hello, heartbeat, fatal, completed, layer: an honest host's own bookkeeping.
    HostDriven,
    /// A commit of a new document, and what follows one per document (first_paint, load,
    /// nav_fail of the shell's navigation).
    CrossDocument,
    LatestState(LatestKind),
    Request(RequestKind),
    /// A renderer crash or hang of one target.
    TabState,
    /// Console lines: a bounded ring per target.
    Log,
}

impl Event {
    pub fn name(&self) -> &'static str {
        match self {
            Event::Hello(_) => "hello",
            Event::Heartbeat { .. } => "heartbeat",
            Event::Fatal { .. } => "fatal",
            Event::Completed { .. } => "completed",
            Event::Layer { .. } => "layer",
            Event::LayerConfig { .. } => "layer_config",
            Event::Commit { .. } => "commit",
            Event::FirstPaint { .. } => "first_paint",
            Event::Load { .. } => "load",
            Event::NavFail { .. } => "nav_fail",
            Event::NavStart { .. } => "nav_start",
            Event::Title { .. } => "title",
            Event::PageMenu { .. } => "page_menu",
            Event::HistoryState { .. } => "history_state",
            Event::ZoomState { .. } => "zoom_state",
            Event::Favicon { .. } => "favicon",
            Event::Url { .. } => "url",
            Event::Security { .. } => "security",
            Event::Loading { .. } => "loading",
            Event::TextInput { .. } => "text_input",
            Event::Notice { .. } => "notice",
            Event::ContentCrash { .. } => "content_crash",
            Event::ContentHang { .. } => "content_hang",
            Event::Request { .. } => "request",
            Event::Console { .. } => "console",
            Event::Lifecycle { .. } => "lifecycle",
            Event::TabFault { .. } => "tab_fault",
        }
    }

    pub fn target(&self) -> Option<u64> {
        match self {
            Event::Hello(_) | Event::Heartbeat { .. } | Event::Fatal { .. } | Event::Completed { .. } => None,
            Event::Layer { target, .. }
            | Event::LayerConfig { target, .. }
            | Event::Commit { target, .. }
            | Event::FirstPaint { target, .. }
            | Event::Load { target, .. }
            | Event::NavFail { target, .. }
            | Event::NavStart { target, .. }
            | Event::PageMenu { target, .. }
            | Event::HistoryState { target, .. }
            | Event::ZoomState { target, .. }
            | Event::Favicon { target, .. }
            | Event::Title { target, .. }
            | Event::Url { target, .. }
            | Event::Security { target, .. }
            | Event::Loading { target, .. }
            | Event::TextInput { target, .. }
            | Event::Notice { target, .. }
            | Event::ContentCrash { target, .. }
            | Event::ContentHang { target, .. }
            | Event::Request { target, .. }
            | Event::Console { target, .. }
            | Event::Lifecycle { target, .. }
            | Event::TabFault { target, .. } => Some(*target),
        }
    }

    /// The document generation the event describes.
    pub fn generation(&self) -> Option<u64> {
        match self {
            Event::Commit { gen, .. }
            | Event::FirstPaint { gen, .. }
            | Event::Load { gen, .. }
            | Event::NavFail { gen, .. }
            | Event::NavStart { gen, .. }
            | Event::PageMenu { gen, .. }
            | Event::HistoryState { gen, .. }
            | Event::ZoomState { gen, .. }
            | Event::Favicon { gen, .. }
            | Event::Title { gen, .. }
            | Event::Url { gen, .. }
            | Event::Security { gen, .. }
            | Event::Loading { gen, .. }
            | Event::TextInput { gen, .. }
            | Event::Notice { gen, .. }
            | Event::ContentCrash { gen, .. }
            | Event::ContentHang { gen, .. }
            | Event::Request { gen, .. }
            | Event::Console { gen, .. }
            | Event::Lifecycle { gen, .. }
            | Event::TabFault { gen, .. } => Some(*gen),
            _ => None,
        }
    }

    pub fn class(&self) -> Class {
        match self {
            Event::Hello(_)
            | Event::Heartbeat { .. }
            | Event::Fatal { .. }
            | Event::Completed { .. }
            | Event::Layer { .. }
            | Event::LayerConfig { .. } => Class::HostDriven,
            Event::Commit { .. } | Event::FirstPaint { .. } | Event::Load { .. } => Class::CrossDocument,
            // A page's own failed navigation is informational, like its start; the failure
            // of a navigation the shell started is not replaced by later ones.
            Event::NavFail { nav, certificate, .. } if *nav == 0 && !certificate => {
                Class::LatestState(LatestKind::NavStart)
            }
            Event::NavFail { .. } => Class::CrossDocument,
            Event::NavStart { .. } => Class::LatestState(LatestKind::NavStart),
            Event::PageMenu { .. } => Class::LatestState(LatestKind::PageMenu),
            Event::HistoryState { .. } => Class::LatestState(LatestKind::HistoryState),
            Event::ZoomState { .. } => Class::LatestState(LatestKind::ZoomState),
            Event::Favicon { .. } => Class::LatestState(LatestKind::Favicon),
            Event::Title { .. } => Class::LatestState(LatestKind::Title),
            Event::Url { .. } => Class::LatestState(LatestKind::Url),
            Event::Security { .. } => Class::LatestState(LatestKind::Security),
            Event::Loading { .. } => Class::LatestState(LatestKind::Loading),
            Event::TextInput { .. } => Class::LatestState(LatestKind::TextInput),
            Event::Notice { kind, .. } => Class::LatestState(LatestKind::Notice(*kind)),
            Event::Lifecycle { .. } => Class::LatestState(LatestKind::Lifecycle),
            Event::ContentCrash { .. } | Event::ContentHang { .. } | Event::TabFault { .. } => Class::TabState,
            Event::Request { kind, .. } => Class::Request(*kind),
            Event::Console { .. } => Class::Log,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Strict JSON object: one level, no duplicate keys.

struct StrictObject(BTreeMap<String, Value>);

impl<'de> Deserialize<'de> for StrictObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Strict;
        impl<'de> Visitor<'de> for Strict {
            type Value = StrictObject;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("one JSON object")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<StrictObject, M::Error> {
                let mut out = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value: Value = map.next_value()?;
                    if out.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate_key"));
                    }
                }
                Ok(StrictObject(out))
            }
        }
        deserializer.deserialize_map(Strict)
    }
}

/// Reads the fields of one event, checking each, and refuses fields left over.
struct Fields {
    map: BTreeMap<String, Value>,
}

type Checked<T> = Result<T, String>;

impl Fields {
    fn take(&mut self, name: &str) -> Checked<Value> {
        self.map.remove(name).ok_or_else(|| format!("missing_{name}"))
    }
    fn integer(&mut self, name: &str, min: u64, max: u64) -> Checked<u64> {
        match self.take(name)? {
            Value::Number(n) => n.as_u64().filter(|v| *v >= min && *v <= max).ok_or_else(|| format!("bad_{name}")),
            _ => Err(format!("bad_{name}")),
        }
    }
    /// A target id or request id: an integer ≥ 1.
    fn id(&mut self, name: &str) -> Checked<u64> {
        self.integer(name, 1, MAX_INT)
    }
    /// A generation, a navigation id or a count: an integer ≥ 0.
    fn count(&mut self, name: &str) -> Checked<u64> {
        self.integer(name, 0, MAX_INT)
    }
    fn number(&mut self, name: &str, min: f64, max: f64) -> Checked<f64> {
        match self.take(name)? {
            Value::Number(n) => {
                n.as_f64().filter(|v| v.is_finite() && *v >= min && *v <= max).ok_or_else(|| format!("bad_{name}"))
            }
            _ => Err(format!("bad_{name}")),
        }
    }
    fn boolean(&mut self, name: &str) -> Checked<bool> {
        match self.take(name)? {
            Value::Bool(b) => Ok(b),
            _ => Err(format!("bad_{name}")),
        }
    }
    fn string(&mut self, name: &str, max_utf16: usize) -> Checked<String> {
        match self.take(name)? {
            Value::String(s) if s.len() <= 4 * max_utf16 && s.encode_utf16().count() <= max_utf16 => Ok(s),
            _ => Err(format!("bad_{name}")),
        }
    }
    /// A page's text: a string, cut to `max_utf16` units at a character boundary.
    fn text(&mut self, name: &str, max_utf16: usize) -> Checked<String> {
        match self.take(name)? {
            Value::String(s) => Ok(cut_utf16(s, max_utf16)),
            _ => Err(format!("bad_{name}")),
        }
    }
    /// A page's string the user decides on in a prompt: never cut. `None` when it is over
    /// `max_utf16` (that request is not shown).
    fn whole(&mut self, name: &str, max_utf16: usize) -> Checked<Option<String>> {
        match self.take(name)? {
            Value::String(s) if s.len() <= 4 * max_utf16 && s.encode_utf16().count() <= max_utf16 => Ok(Some(s)),
            Value::String(_) => Ok(None),
            _ => Err(format!("bad_{name}")),
        }
    }
    /// A page's address: a string; `None` when it is over [`MAX_URL`] (a fault of the tab).
    fn address(&mut self, name: &str) -> Checked<Option<String>> {
        match self.take(name)? {
            Value::String(s) if s.len() <= 4 * MAX_URL && s.encode_utf16().count() <= MAX_URL => Ok(Some(s)),
            Value::String(_) => Ok(None),
            _ => Err(format!("bad_{name}")),
        }
    }
    fn optional_boolean(&mut self, name: &str) -> Checked<Option<bool>> {
        if self.map.contains_key(name) {
            self.boolean(name).map(Some)
        } else {
            Ok(None)
        }
    }
    fn optional_string(&mut self, name: &str, max_utf16: usize) -> Checked<Option<String>> {
        if self.map.contains_key(name) {
            self.string(name, max_utf16).map(Some)
        } else {
            Ok(None)
        }
    }
    /// An engine error code: a nonzero integer that fits in 32 bits (Chromium's are negative).
    fn optional_error_code(&mut self, name: &str) -> Checked<Option<i32>> {
        match self.map.remove(name) {
            None => Ok(None),
            Some(Value::Number(n)) => n
                .as_i64()
                .and_then(|v| i32::try_from(v).ok())
                .filter(|v| *v != 0)
                .map(Some)
                .ok_or_else(|| format!("bad_{name}")),
            Some(_) => Err(format!("bad_{name}")),
        }
    }
    fn choice<T: Copy>(&mut self, name: &str, options: &[(&str, T)]) -> Checked<T> {
        let text = self.string(name, 32)?;
        options.iter().find(|(key, _)| *key == text).map(|(_, value)| *value).ok_or_else(|| format!("bad_{name}"))
    }
    fn finish<T>(self, value: T) -> Checked<T> {
        match self.map.keys().next() {
            Some(extra) => Err(format!("unknown_field_{extra}")),
            None => Ok(value),
        }
    }
}

fn too_long(target: u64, gen: u64) -> Event {
    Event::TabFault { target, gen, reason: "url_too_long".into() }
}

fn cut_utf16(mut s: String, max_utf16: usize) -> String {
    let mut units = 0;
    for (at, c) in s.char_indices() {
        units += c.len_utf16();
        if units > max_utf16 {
            s.truncate(at);
            break;
        }
    }
    s
}

/// Replaces every `\uD800`–`\uDFFF` escape that is not half of a surrogate pair with
/// `\ufffd`, inside strings only. Borrowed when there is none (the common case).
pub fn replace_lone_surrogates(line: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    fn hex4(bytes: &[u8]) -> Option<u16> {
        let text = std::str::from_utf8(bytes.get(..4)?).ok()?;
        if !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u16::from_str_radix(text, 16).ok()
    }
    let surrogate_escape = |at: usize| -> Option<u16> {
        if line.get(at) == Some(&b'\\') && matches!(line.get(at + 1), Some(b'u')) {
            hex4(&line[at + 2..]).filter(|unit| (0xD800..=0xDFFF).contains(unit))
        } else {
            None
        }
    };
    if !line.windows(3).any(|w| w[0] == b'\\' && w[1] == b'u' && (w[2] | 0x20) == b'd') {
        return std::borrow::Cow::Borrowed(line);
    }
    let mut out = Vec::with_capacity(line.len());
    let (mut at, mut in_string) = (0, false);
    while at < line.len() {
        let byte = line[at];
        if !in_string {
            in_string = byte == b'"';
            out.push(byte);
            at += 1;
            continue;
        }
        match byte {
            b'"' => {
                in_string = false;
                out.push(byte);
                at += 1;
            }
            b'\\' => match surrogate_escape(at) {
                Some(0xD800..=0xDBFF) if surrogate_escape(at + 6).is_some_and(|low| low >= 0xDC00) => {
                    out.extend_from_slice(&line[at..at + 12]);
                    at += 12;
                }
                Some(_) => {
                    out.extend_from_slice(br"\ufffd");
                    at += 6;
                }
                None => {
                    // Any other escape: copy it whole, so an escaped backslash is not read
                    // as the start of another.
                    let end = (at + 2).min(line.len());
                    out.extend_from_slice(&line[at..end]);
                    at = end;
                }
            },
            _ => {
                out.push(byte);
                at += 1;
            }
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Parses and validates one line (without its newline). The error is the reason code that
/// follows `malformed_event:`.
pub fn parse_event(line: &[u8]) -> Result<Event, String> {
    let line = replace_lone_surrogates(line);
    let object: StrictObject = serde_json::from_slice(&line).map_err(|error| {
        let text = error.to_string();
        if text.starts_with("duplicate_key") {
            "duplicate_key".to_owned()
        } else if error.is_data() {
            "not_an_object".to_owned()
        } else {
            "json".to_owned()
        }
    })?;
    let mut f = Fields { map: object.0 };
    let name = match f.map.remove("event") {
        Some(Value::String(name)) if name.len() <= 32 => name,
        _ => return Err("no_event_name".into()),
    };
    let target_gen = |f: &mut Fields| -> Checked<(u64, u64)> { Ok((f.id("target")?, f.count("gen")?)) };
    let event = match name.as_str() {
        "hello" => {
            let hello = Hello {
                token: f.string("token", 64)?,
                pid: f.integer("pid", 1, i32::MAX as u64)?,
                protocol: f.id("protocol")?,
                engine: f.string("engine", 32)?,
                build_id: f.string("build_id", 64)?,
                test_hooks: f.boolean("test_hooks")?,
                restore_full: f.boolean("restore_full")?,
                presentation: f.choice(
                    "presentation",
                    &[("frames", Presentation::Frames), ("remote_layer", Presentation::RemoteLayer)],
                )?,
                sandboxed: f.optional_boolean("sandboxed")?,
            };
            f.finish(Event::Hello(hello))?
        }
        "heartbeat" => {
            let n = f.id("n")?;
            f.finish(Event::Heartbeat { n })?
        }
        "fatal" => {
            let reason = f.string("reason", 256)?;
            f.finish(Event::Fatal { reason })?
        }
        "completed" => {
            let (id, ok, error) = (f.id("id")?, f.boolean("ok")?, f.optional_string("error", 64)?);
            f.finish(Event::Completed { id, ok, error })?
        }
        "layer" => {
            let target = f.id("target")?;
            let context_id = f.integer("context_id", 1, u32::MAX as u64)? as u32;
            let (width, height) = (f.number("w", 1.0, 16384.0)?, f.number("h", 1.0, 16384.0)?);
            let scale = f.number("scale", 1.0, 4.0)?;
            f.finish(Event::Layer { target, context_id, width, height, scale })?
        }
        "layer_config" => {
            let target = f.id("target")?;
            let config_seq = f.integer("config_seq", 1, u32::MAX as u64)? as u32;
            let (width, height) = (f.number("w", 1.0, 16384.0)?, f.number("h", 1.0, 16384.0)?);
            let scale = f.number("scale", 1.0, 8.0)?;
            f.finish(Event::LayerConfig { target, config_seq, width, height, scale })?
        }
        "commit" => {
            let (target, gen) = target_gen(&mut f)?;
            // A commit creates a document: generation 0 is "none yet".
            if gen == 0 {
                return Err("bad_gen".into());
            }
            let (nav, url, secure_content) = (f.count("nav")?, f.address("url")?, f.boolean("secure_content")?);
            let error = f.optional_error_code("error")?;
            match url {
                Some(url) => f.finish(Event::Commit { target, gen, nav, url, secure_content, error })?,
                None => f.finish(too_long(target, gen))?,
            }
        }
        "first_paint" => {
            let (target, gen) = target_gen(&mut f)?;
            f.finish(Event::FirstPaint { target, gen })?
        }
        "load" => {
            let (target, gen) = target_gen(&mut f)?;
            f.finish(Event::Load { target, gen })?
        }
        "nav_fail" => {
            let (target, gen) = target_gen(&mut f)?;
            let (nav, url) = (f.count("nav")?, f.address("url")?);
            let (certificate, cancelled) = (f.boolean("certificate")?, f.boolean("cancelled")?);
            let reason = if f.map.contains_key("reason") {
                Some(f.choice("reason", &[("resubmit_required", NavFailReason::ResubmitRequired)])?)
            } else {
                None
            };
            match url {
                Some(url) => f.finish(Event::NavFail { target, gen, nav, url, certificate, cancelled, reason })?,
                None => f.finish(too_long(target, gen))?,
            }
        }
        "nav_start" => {
            let (target, gen) = target_gen(&mut f)?;
            let (nav, url) = (f.count("nav")?, f.address("url")?);
            match url {
                Some(url) => f.finish(Event::NavStart { target, gen, nav, url })?,
                None => f.finish(too_long(target, gen))?,
            }
        }
        "page_menu" => {
            let (target, gen) = target_gen(&mut f)?;
            let link = f.string("link", 8192)?;
            let selection = f.boolean("selection")?;
            let editable = f.boolean("editable")?;
            f.finish(Event::PageMenu { target, gen, link, selection, editable })?
        }
        "zoom_state" => {
            let (target, gen) = target_gen(&mut f)?;
            let percent = f.integer("percent", 25, 500)? as u16;
            f.finish(Event::ZoomState { target, gen, percent })?
        }
        "history_state" => {
            let (target, gen) = target_gen(&mut f)?;
            let back = f.boolean("back")?;
            let forward = f.boolean("forward")?;
            f.finish(Event::HistoryState { target, gen, back, forward })?
        }
        "favicon" => {
            let (target, gen) = target_gen(&mut f)?;
            // Decoded square BGRA only. Preserve the source size up to 68 px (34 pt at 2x).
            let hex = f.string("bgra", 68 * 68 * 8)?;
            let side = (hex.len() / 8).isqrt();
            if side == 0 || hex.len() != side * side * 8 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err("bad_bgra".into());
            }
            let bgra = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
            f.finish(Event::Favicon { target, gen, bgra })?
        }
        "title" => {
            let (target, gen) = target_gen(&mut f)?;
            let title = f.text("title", MAX_TITLE)?;
            f.finish(Event::Title { target, gen, title })?
        }
        "url" => {
            let (target, gen) = target_gen(&mut f)?;
            match f.address("url")? {
                Some(url) => f.finish(Event::Url { target, gen, url })?,
                None => f.finish(too_long(target, gen))?,
            }
        }
        "security" => {
            let (target, gen) = target_gen(&mut f)?;
            let secure_content = f.boolean("secure_content")?;
            f.finish(Event::Security { target, gen, secure_content })?
        }
        "loading" => {
            let (target, gen) = target_gen(&mut f)?;
            let (loading, progress) = (f.boolean("loading")?, f.number("progress", 0.0, 1.0)?);
            f.finish(Event::Loading { target, gen, loading, progress })?
        }
        "text_input" => {
            let (target, gen) = target_gen(&mut f)?;
            let mode = f.choice(
                "mode",
                &[
                    ("none", TextMode::None),
                    ("text", TextMode::Text),
                    ("password", TextMode::Password),
                    ("number", TextMode::Number),
                    ("email", TextMode::Email),
                    ("url", TextMode::Url),
                    ("tel", TextMode::Tel),
                    ("search", TextMode::Search),
                ],
            )?;
            let range = 1e6;
            let (x, y) = (f.number("x", -range, range)?, f.number("y", -range, range)?);
            let (w, h) = (f.number("w", 0.0, range)?, f.number("h", 0.0, range)?);
            f.finish(Event::TextInput { target, gen, mode, x, y, w, h })?
        }
        "notice" => {
            let (target, gen) = target_gen(&mut f)?;
            let kind = f.choice(
                "kind",
                &[("blocked_popup", NoticeKind::BlockedPopup), ("external_protocol", NoticeKind::ExternalProtocol)],
            )?;
            let count = f.count("count")?;
            f.finish(Event::Notice { target, gen, kind, count })?
        }
        "content_crash" => {
            let (target, gen) = target_gen(&mut f)?;
            f.finish(Event::ContentCrash { target, gen })?
        }
        "content_hang" => {
            let (target, gen) = target_gen(&mut f)?;
            let responsive = f.boolean("responsive")?;
            f.finish(Event::ContentHang { target, gen, responsive })?
        }
        "permission_request" => {
            let (target, gen) = target_gen(&mut f)?;
            let req = f.id("req")?;
            let name = f.choice(
                "kind",
                &[
                    ("camera", "camera"),
                    ("microphone", "microphone"),
                    ("geolocation", "geolocation"),
                    ("notifications", "notifications"),
                    ("clipboard_read", "clipboard_read"),
                    ("midi", "midi"),
                    ("storage_access", "storage_access"),
                ],
            )?;
            let detail = RequestDetail::Permission { name: name.to_owned() };
            f.finish(Event::Request { target, gen, req, kind: RequestKind::Permission, detail })?
        }
        "dialog" => {
            let (target, gen) = target_gen(&mut f)?;
            let req = f.id("req")?;
            let kind = f.choice(
                "kind",
                &[("alert", "alert"), ("confirm", "confirm"), ("prompt", "prompt"), ("beforeunload", "beforeunload")],
            )?;
            let detail = match f.whole("message", 1024)? {
                Some(message) => RequestDetail::Dialog { kind: kind.to_owned(), message },
                None => RequestDetail::Unshowable { reason: "message_too_long".into() },
            };
            f.finish(Event::Request { target, gen, req, kind: RequestKind::Dialog, detail })?
        }
        "download_request" => {
            let (target, gen) = target_gen(&mut f)?;
            let req = f.id("req")?;
            let (filename, url) = (f.whole("filename", 255)?, f.address("url")?);
            match url {
                Some(url) => {
                    let detail = match filename {
                        Some(filename) if !filename.contains('\u{FFFD}') => RequestDetail::Download { filename, url },
                        Some(_) => RequestDetail::Unshowable { reason: "filename_not_text".into() },
                        None => RequestDetail::Unshowable { reason: "filename_too_long".into() },
                    };
                    f.finish(Event::Request { target, gen, req, kind: RequestKind::Download, detail })?
                }
                None => f.finish(too_long(target, gen))?,
            }
        }
        "new_window" => {
            let (target, gen) = target_gen(&mut f)?;
            let req = f.id("req")?;
            let (url, user_gesture) = (f.address("url")?, f.boolean("user_gesture")?);
            match url {
                Some(url) => {
                    let detail = RequestDetail::NewWindow { url, user_gesture };
                    f.finish(Event::Request { target, gen, req, kind: RequestKind::NewWindow, detail })?
                }
                None => f.finish(too_long(target, gen))?,
            }
        }
        "console" => {
            let (target, gen) = target_gen(&mut f)?;
            let level = f.choice(
                "level",
                &[
                    ("debug", ConsoleLevel::Debug),
                    ("info", ConsoleLevel::Info),
                    ("warn", ConsoleLevel::Warn),
                    ("error", ConsoleLevel::Error),
                ],
            )?;
            let message = f.text("message", MAX_CONSOLE)?;
            f.finish(Event::Console { target, gen, level, message })?
        }
        "lifecycle" => {
            let (target, gen) = target_gen(&mut f)?;
            let state = f.choice(
                "state",
                &[
                    ("running", LifeState::Running),
                    ("background", LifeState::Background),
                    ("frozen", LifeState::Frozen),
                ],
            )?;
            let awake = match f.take("awake")? {
                Value::Array(items) if items.len() <= AWAKE.len() => {
                    let mut out: Vec<Awake> = Vec::with_capacity(items.len());
                    for item in items {
                        let reason = match item {
                            Value::String(name) => AWAKE.iter().find(|(n, _)| *n == name).map(|(_, a)| *a),
                            _ => None,
                        };
                        match reason {
                            Some(reason) if !out.contains(&reason) => out.push(reason),
                            _ => return Err("bad_awake".into()),
                        }
                    }
                    out.sort();
                    out
                }
                _ => return Err("bad_awake".into()),
            };
            let freezable = f.boolean("freezable")?;
            let refused = if f.map.contains_key("refused") {
                Some(f.choice(
                    "refused",
                    &[
                        ("awake", FreezeRefusal::Awake),
                        ("unsupported", FreezeRefusal::Unsupported),
                        ("not_hidden", FreezeRefusal::NotHidden),
                    ],
                )?)
            } else {
                None
            };
            // A frozen target has nothing awake, and only a host that can freeze freezes.
            if state == LifeState::Frozen && (!awake.is_empty() || !freezable || refused.is_some()) {
                return Err("bad_state".into());
            }
            f.finish(Event::Lifecycle { target, gen, state, awake, freezable, refused })?
        }
        _ => return Err("unknown_event".into()),
    };
    Ok(event)
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    fn parse(line: &str) -> Result<Event, String> {
        parse_event(line.as_bytes())
    }

    #[test]
    fn page_menu_rejects_text_and_invalid_types() {
        let json = r#"{"event":"page_menu","target":4,"gen":2,"selection":true,"editable":false,"link":""}"#;
        assert!(matches!(parse(json), Ok(Event::PageMenu { target: 4, gen: 2, selection: true, editable: false, .. })));
        assert!(parse(&json.replace("true", "1")).is_err());
        assert!(parse(&json.replace("true", r#"true,"value":"extra""#)).is_err());
    }

    #[test]
    fn zoom_is_scoped_to_a_document_and_bounded() {
        let line = r#"{"event":"zoom_state","target":1,"gen":2,"percent":125}"#;
        assert!(matches!(parse(line), Ok(Event::ZoomState { target: 1, gen: 2, percent: 125 })));
        for bad in ["24", "501", "-1", "99.5", "null"] {
            assert!(parse(&line.replace("125", bad)).is_err());
        }
    }

    #[test]
    fn history_bounds_are_two_engine_flags_for_one_document() {
        let line = r#"{"event":"history_state","target":1,"gen":2,"back":true,"forward":false}"#;
        assert!(matches!(parse(line), Ok(Event::HistoryState { target: 1, gen: 2, back: true, forward: false })));
        assert!(parse(&line.replace("true", "1")).is_err());
        assert!(parse(&line.replace("forward", "unknown")).is_err());
    }

    #[test]
    fn favicon_accepts_only_known_rasters() {
        let icon = |hex: &str| parse(&format!(r#"{{"event":"favicon","target":1,"gen":2,"bgra":"{hex}"}}"#));
        assert!(
            matches!(icon(&"ff00aa55".repeat(256)), Ok(Event::Favicon { bgra, .. }) if bgra == [255,0,170,85].repeat(256))
        );
        assert!(matches!(icon(&"ff00aa55".repeat(1024)), Ok(Event::Favicon { bgra, .. }) if bgra.len() == 4096));
        for side in [24, 33, 48, 64, 68] {
            assert!(icon(&"ff00aa55".repeat(side * side)).is_ok());
        }
        for bad in [String::new(), "0".repeat(69 * 69 * 8), "0".repeat(32 * 33 * 8), "0".repeat(8191), "0".repeat(8193), "0".repeat(2047), "0".repeat(2049), "é".repeat(1024), "g".repeat(2048)] {
            assert!(icon(&bad).is_err());
        }
    }

    #[test]
    fn lifecycle_events_are_strict() {
        let ok = parse(
            r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":["loading","audio"],"freezable":true}"#,
        );
        assert_eq!(
            ok,
            Ok(Event::Lifecycle {
                target: 1,
                gen: 2,
                state: LifeState::Background,
                awake: vec![Awake::Audio, Awake::Loading],
                freezable: true,
                refused: None
            })
        );
        let refused = parse(
            r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":["connection"],"freezable":true,"refused":"awake"}"#,
        );
        assert!(matches!(refused, Ok(Event::Lifecycle { refused: Some(FreezeRefusal::Awake), .. })));
        for (line, why) in [
            (
                r#"{"event":"lifecycle","target":1,"gen":2,"state":"frozen","awake":["audio"],"freezable":true}"#,
                "bad_state",
            ),
            (r#"{"event":"lifecycle","target":1,"gen":2,"state":"frozen","awake":[],"freezable":false}"#, "bad_state"),
            (r#"{"event":"lifecycle","target":1,"gen":2,"state":"asleep","awake":[],"freezable":true}"#, "bad_state"),
            (
                r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":["audio","audio"],"freezable":true}"#,
                "bad_awake",
            ),
            (
                r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":["music"],"freezable":true}"#,
                "bad_awake",
            ),
            (
                r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":["audio","capture","connection","request","question","loading","worker","shared_state","audio"],"freezable":true}"#,
                "bad_awake",
            ),
            (
                r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":"audio","freezable":true}"#,
                "bad_awake",
            ),
            (
                r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":[],"freezable":true,"refused":"tired"}"#,
                "bad_refused",
            ),
            (
                r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":[],"freezable":true,"x":1}"#,
                "unknown_field_x",
            ),
            (r#"{"event":"lifecycle","target":1,"gen":2,"state":"background","awake":[]}"#, "missing_freezable"),
        ] {
            assert_eq!(parse(line), Err(why.to_owned()), "{line}");
        }
        assert_eq!(ok.unwrap().class(), Class::LatestState(LatestKind::Lifecycle));
    }

    #[test]
    fn a_nav_fail_may_say_a_resubmit_is_required_and_nothing_else() {
        let line = r#"{"event":"nav_fail","target":1,"gen":3,"nav":4,"url":"http://a.test/posted","certificate":false,"cancelled":true,"reason":"resubmit_required"}"#;
        assert_eq!(
            parse(line),
            Ok(Event::NavFail {
                target: 1,
                gen: 3,
                nav: 4,
                url: "http://a.test/posted".into(),
                certificate: false,
                cancelled: true,
                reason: Some(NavFailReason::ResubmitRequired)
            })
        );
        let plain = r#"{"event":"nav_fail","target":1,"gen":3,"nav":4,"url":"http://a.test/","certificate":false,"cancelled":true}"#;
        assert!(matches!(parse(plain), Ok(Event::NavFail { reason: None, .. })));
        for (line, why) in [
            (
                r#"{"event":"nav_fail","target":1,"gen":3,"nav":4,"url":"http://a.test/","certificate":false,"cancelled":true,"reason":"tired"}"#,
                "bad_reason",
            ),
            (
                r#"{"event":"nav_fail","target":1,"gen":3,"nav":4,"url":"http://a.test/","certificate":false,"cancelled":true,"reason":1}"#,
                "bad_reason",
            ),
        ] {
            assert_eq!(parse(line), Err(why.to_owned()), "{line}");
        }
    }
}
