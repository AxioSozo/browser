//! The navigation record of one tab: owned by the shell, written only from validated
//! events, never from the host's word on origin or security (I3, contract §16).
//!
//! - The **committed** address, origin and security change only on a commit. A pending
//!   navigation (typed, an agent's, a restore) is kept apart and never shown as committed.
//! - The **cause** of each committed document is the shell's: the cause it sent with the
//!   navigation id the commit names, or [`NavCause::Page`] for a commit the shell did not
//!   start (`nav` 0, or a navigation whose record was already settled).
//! - **Pending ends at any commit.** A commit of the pending navigation settles it; a commit
//!   of any other document (the page's, an older navigation's, one that collapsed away
//!   before the shell applied it) cancels it as pending: the tab never shows another
//!   document, uncovered, under an address said to be loading. A cancelled navigation that
//!   still commits later keeps its cause.
//! - A **same-document** address change (fragment, `pushState`) must keep the committed
//!   origin; one that does not is a fault of that tab.
//! - **Requests are asked under the origin the shell knows** ([`NavRecord::request_origin`]):
//!   the committed origin, or for an `about:blank` document the origin it inherited from
//!   the document that created it, as the shell recorded it ([`NavRecord::inherit_from`]).
//!   When the shell does not know it (the page navigated the tab to `about:blank`, or the
//!   user did), there is none, and the shell refuses the request without UI.
//! - Security only goes down within a document; a failure page is never secure.
//!
//! Generations: `host_generation` is the host's id of the committed document (it starts
//! again with each host); `generation` counts the commits the shell accepted for this tab.

use std::collections::VecDeque;

use crate::origin;

/// Who started a navigation (contract §15.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavCause {
    /// Typed, a bookmark, the reload button, selecting a tab.
    User,
    Agent,
    /// Content: a link, a form, script, a redirect the shell did not start.
    Page,
    /// The shell's automatic reload after an engine restart.
    Restore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub nav: u64,
    pub url: String,
    pub cause: NavCause,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Certificate,
    Load,
    /// The host refused to start the navigation (`completed` with `ok: false`).
    Refused,
    /// A first user request had no replacement channel for its document.
    NoDocumentChannel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    /// The address that failed, as the shell shows it (or the host's text if not showable).
    pub url: String,
}

/// What applying an event did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    Applied,
    /// About another document or a navigation the shell has replaced: ignored.
    Dropped,
    /// A page could have caused it: ends this tab only.
    TabFault(&'static str),
    /// Only a wrong host sends it: ends the host.
    HostFault(&'static str),
}

/// Navigations the shell issued and that may still commit, newest last.
const ISSUED: usize = 8;

#[derive(Clone, Debug)]
pub struct NavRecord {
    generation: u64,
    host_generation: u64,
    url: String,
    origin: String,
    secure: bool,
    cause: Option<NavCause>,
    failure: Option<Failure>,
    issued: VecDeque<Pending>,
    /// The newest navigation the shell issued and that has not settled.
    pending: Option<u64>,
    /// The page's own navigation in progress (from `nav_start` with `nav` 0): shown as
    /// loading, never as committed.
    page_pending: Option<String>,
    last_nav: u64,
    /// The first navigation id given to the current host: older ids were never its own.
    host_first_nav: u64,
    /// The origin the tab's first document inherits if it is `about:blank` (the opener's).
    creator: Option<String>,
    request_origin: Option<String>,
    /// The committed document is the engine's error page for a failed load (its code).
    error: Option<i32>,
    /// What a resume or a reload of an unbound tab loads as the user's: the last
    /// committed address that was not a page-chosen error (§15.4, review finding 2).
    resumable: Option<String>,
}

impl Default for NavRecord {
    fn default() -> Self {
        NavRecord {
            generation: 0,
            host_generation: 0,
            url: String::new(),
            origin: "null".into(),
            secure: false,
            cause: None,
            failure: None,
            issued: VecDeque::new(),
            pending: None,
            page_pending: None,
            last_nav: 0,
            host_first_nav: 1,
            creator: None,
            request_origin: None,
            error: None,
            resumable: None,
        }
    }
}

impl NavRecord {
    /// Commits the shell accepted.
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// The host's generation of the committed document (0: none yet in this host).
    pub fn host_generation(&self) -> u64 {
        self.host_generation
    }
    /// The committed address, for display (no userinfo); empty before the first commit.
    pub fn url(&self) -> &str {
        &self.url
    }
    pub fn origin(&self) -> &str {
        &self.origin
    }
    pub fn secure(&self) -> bool {
        self.secure
    }
    /// Who started the committed document.
    pub fn cause(&self) -> Option<NavCause> {
        self.cause
    }
    pub fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    /// Only a new tab's own uncommitted, displayable user request. This is
    /// never a committed origin, a session entry or an automatic reload.
    pub fn first_page_retry(&self) -> Option<&str> {
        let failure = self.failure.as_ref()?;
        (self.generation == 0 && self.pending.is_none() && self.page_pending.is_none()
            && failure.kind == FailureKind::NoDocumentChannel)
            .then_some(failure.url.as_str())
    }
    /// The committed document is the engine's error page for a failed load: its error code.
    pub fn error(&self) -> Option<i32> {
        self.error
    }
    /// The shell's own navigation in progress, if any: never the committed address.
    pub fn pending(&self) -> Option<&Pending> {
        let nav = self.pending?;
        self.issued.iter().find(|p| p.nav == nav)
    }
    /// The address a resume loads as the user's: the committed address, unless it is an
    /// error document of a navigation the page chose; then the last one before it. Always
    /// [`origin::loadable`].
    pub fn resumable(&self) -> Option<&str> {
        self.resumable.as_deref()
    }

    pub fn page_pending(&self) -> Option<&str> {
        self.page_pending.as_deref()
    }
    /// The origin a request of the committed document is asked under, or `None` when the
    /// shell cannot name it (an `about:blank` document whose creator it did not record).
    pub fn request_origin(&self) -> Option<&str> {
        self.request_origin.as_deref()
    }

    /// The tab was opened for a document of `origin` (a new window it asked for): an
    /// `about:blank` first document inherits that origin. An opaque origin (`null`) is no
    /// origin to inherit.
    pub fn inherit_from(&mut self, origin: Option<&str>) {
        self.creator = origin.filter(|o| *o != "null").map(str::to_owned);
    }

    fn valid_nav(&self, nav: u64) -> bool {
        nav == 0 || (nav >= self.host_first_nav && nav <= self.last_nav)
    }

    /// Commits the host reported for this tab that collapsed away before the shell applied
    /// them (§7.4: one commit per target per refresh), in the order read, `(gen, nav)`;
    /// `last_gen` is the generation of the commit that replaced them. They are checked as
    /// commits are, and the navigations they name are settled: none stays pending.
    pub fn apply_collapsed(&mut self, collapsed: &[(u64, u64)], last_gen: u64) -> Apply {
        let mut previous = self.host_generation;
        for &(gen, nav) in collapsed {
            if gen <= previous || gen >= last_gen {
                return Apply::HostFault("generation_not_increasing");
            }
            if !self.valid_nav(nav) {
                return Apply::HostFault("unknown_navigation");
            }
            previous = gen;
        }
        for &(_, nav) in collapsed {
            if nav != 0 {
                self.issued.retain(|p| p.nav != nav);
            }
        }
        if !collapsed.is_empty() {
            self.pending = None;
        }
        Apply::Applied
    }

    /// The shell starts a navigation: returns its id (never 0, never reused by this tab).
    pub fn begin(&mut self, url: &str, cause: NavCause) -> u64 {
        if self.failure.as_ref().is_some_and(|f| f.kind == FailureKind::NoDocumentChannel) {
            self.failure = None;
        }
        self.last_nav += 1;
        if self.issued.len() == ISSUED {
            self.issued.pop_front();
        }
        self.issued.push_back(Pending { nav: self.last_nav, url: url.to_owned(), cause });
        self.pending = Some(self.last_nav);
        self.last_nav
    }

    pub fn apply_commit(&mut self, gen: u64, nav: u64, url: &str, secure_content: bool) -> Apply {
        if gen <= self.host_generation {
            return Apply::HostFault("generation_not_increasing");
        }
        if !self.valid_nav(nav) {
            return Apply::HostFault("unknown_navigation");
        }
        let Some(address) = origin::parse(url) else {
            return Apply::TabFault("commit_url_not_allowed");
        };
        self.commit_document(gen, nav, address, secure_content, None);
        Apply::Applied
    }

    /// A commit of the engine's own error document for a failed load of `url` (contract §4,
    /// §16). It is an **opaque** document whatever `url` says: origin `null`, no request
    /// origin (its requests are refused without UI), never secure. `url` is the address the
    /// page asked for, so any scheme is accepted and shown escaped, never parsed into an
    /// origin.
    pub fn apply_error_commit(&mut self, gen: u64, nav: u64, url: &str, code: i32) -> Apply {
        if gen <= self.host_generation {
            return Apply::HostFault("generation_not_increasing");
        }
        if !self.valid_nav(nav) {
            return Apply::HostFault("unknown_navigation");
        }
        let display = origin::parse(url).map_or_else(|| shown(url), |a| a.display);
        let address = origin::Address { origin: "null".into(), display, https: false, inherits: false };
        self.commit_document(gen, nav, address, false, Some(code));
        self.request_origin = None;
        Apply::Applied
    }

    fn commit_document(
        &mut self,
        gen: u64,
        nav: u64,
        address: origin::Address,
        secure_content: bool,
        error: Option<i32>,
    ) {
        // A navigation the shell issued keeps its cause; an older one whose record is gone,
        // or none, is the page's (the least trusted cause).
        let cause = match nav {
            0 => NavCause::Page,
            nav => self.issued.iter().find(|p| p.nav == nav).map_or(NavCause::Page, |p| p.cause),
        };
        // An address the shell itself issued (a window the user allowed loads with cause
        // `page`), not one the page redirected to (re-check rc1).
        let shell_issued = self.issued.iter().any(|p| p.url == address.display);
        if nav != 0 {
            self.issued.retain(|p| p.nav > nav);
        }
        // Settled, or cancelled as pending by another document's commit.
        self.pending = None;
        self.request_origin = match (address.inherits, self.generation) {
            (false, _) => Some(address.origin.clone()),
            // Only the tab's first document is the one its opener created.
            (true, 0) => self.creator.clone(),
            (true, _) => None,
        };
        self.creator = None;
        self.host_generation = gen;
        self.generation += 1;
        self.secure = address.https && secure_content;
        self.origin = address.origin;
        self.url = address.display;
        self.cause = Some(cause);
        self.failure = None;
        self.page_pending = None;
        self.error = error;
        // An error document's address is the one its navigation asked for: the shell's
        // own (user, agent, restore, or an address it issued itself, such as an allowed
        // window's) may load again; one a page chose never as the user's.
        if (error.is_none() || cause != NavCause::Page || shell_issued) && origin::loadable(&self.url) {
            self.resumable = Some(self.url.clone());
        }
    }

    /// A same-document address change of document `gen`.
    pub fn apply_same_document(&mut self, gen: u64, url: &str) -> Apply {
        if gen != self.host_generation {
            return Apply::Dropped;
        }
        match origin::parse(url) {
            Some(address) if address.origin == self.origin => {
                self.url = address.display;
                if self.error.is_none() && origin::loadable(&self.url) {
                    self.resumable = Some(self.url.clone());
                }
                Apply::Applied
            }
            _ => Apply::TabFault("origin_changed_without_commit"),
        }
    }

    pub fn apply_security(&mut self, gen: u64, secure_content: bool) -> Apply {
        if gen != self.host_generation {
            return Apply::Dropped;
        }
        // A document only ever gets less secure.
        if !secure_content {
            self.secure = false;
        }
        Apply::Applied
    }

    /// The page's own navigation started (`nav` 0) in document `gen`.
    pub fn apply_nav_start(&mut self, gen: u64, nav: u64, url: &str) -> Apply {
        if nav != 0 || gen != self.host_generation {
            return Apply::Dropped;
        }
        self.page_pending = Some(origin::parse(url).map_or_else(|| url.to_owned(), |a| a.display));
        Apply::Applied
    }

    pub fn apply_failure(&mut self, gen: u64, nav: u64, url: &str, certificate: bool, cancelled: bool) -> Apply {
        if nav != 0 && self.pending != Some(nav) {
            return Apply::Dropped;
        }
        if nav == 0 && gen != self.host_generation {
            return Apply::Dropped;
        }
        let failed_url = match (origin::parse(url), self.pending()) {
            (Some(address), _) => address.display,
            (None, Some(pending)) => pending.url.clone(),
            (None, None) => String::new(),
        };
        if nav != 0 {
            self.pending = None;
        } else {
            self.page_pending = None;
        }
        if cancelled {
            return Apply::Applied;
        }
        // The shell draws the error page; it is never secure, whatever was committed.
        self.failure = Some(Failure {
            kind: if certificate { FailureKind::Certificate } else { FailureKind::Load },
            url: failed_url,
        });
        self.secure = false;
        Apply::Applied
    }

    /// The host refused the shell's navigation `nav` (`completed` with `ok: false`): it never
    /// starts, so it is no longer pending, and the shell shows that it failed. The committed
    /// document stays; like a failed load, the tab is no longer shown as secure.
    pub fn apply_refused(&mut self, nav: u64) -> Apply {
        if self.pending != Some(nav) {
            return Apply::Dropped;
        }
        let url = self.pending().map(|p| p.url.clone()).unwrap_or_default();
        self.pending = None;
        self.failure = Some(Failure { kind: FailureKind::Refused, url });
        self.secure = false;
        Apply::Applied
    }

    pub(crate) fn apply_missing_channel(&mut self, nav: u64) -> Apply {
        let first = self.generation == 0 && self.pending().is_some_and(|p| {
            p.nav == nav && p.cause == NavCause::User && origin::loadable(&p.url)
                && (p.url.starts_with("https://") || p.url.starts_with("http://"))
        });
        let applied = self.apply_refused(nav);
        if first && applied == Apply::Applied {
            self.failure.as_mut().expect("refusal recorded").kind = FailureKind::NoDocumentChannel;
        }
        applied
    }

    /// The tab moves to a new host: the host's generations start again. The committed
    /// address stays (it is what a restore loads); navigation ids continue.
    pub fn reset_for_new_host(&mut self) {
        self.host_generation = 0;
        self.issued.clear();
        self.pending = None;
        self.page_pending = None;
        self.host_first_nav = self.last_nav + 1;
    }
}

/// An address the shell does not parse, as it is shown: printable ASCII as it is, every
/// other byte percent-escaped, so nothing in it can pass for something else.
fn shown(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for byte in url.bytes() {
        if (0x21..=0x7e).contains(&byte) && byte != b'%' {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_channel_retries_only_the_first_user_address() {
        let mut r = NavRecord::default();
        let url = "https://one.test/a";
        let old = r.begin("https://old.test/", NavCause::User);
        let id = r.begin(url, NavCause::User);
        assert_eq!(r.apply_missing_channel(old), Apply::Dropped);
        assert_eq!(r.first_page_retry(), None);
        assert_eq!(r.apply_missing_channel(id), Apply::Applied);
        assert_eq!(r.first_page_retry(), Some(url));
        assert_eq!((r.url(), r.secure(), r.resumable()), ("", false, None));
        assert!(r.pending().is_none());
        let next = r.begin(url, NavCause::User);
        assert_eq!(r.first_page_retry(), None);
        assert_eq!(r.apply_commit(2, next, url, true), Apply::Applied);
        let other = r.begin("https://new.test/", NavCause::User);
        assert_eq!(r.apply_missing_channel(other), Apply::Applied);
        assert_eq!(r.url(), url);
        assert_eq!(r.first_page_retry(), None);
    }

    #[test]
    fn ordinary_failures_and_non_user_loads_never_supply_retry_addresses() {
        for (cause, url) in [
            (NavCause::Restore, "https://one.test/"),
            (NavCause::Page, "https://one.test/"),
            (NavCause::Agent, "https://one.test/"),
            (NavCause::User, "about:blank"),
            (NavCause::User, "https://demo@one.test/"),
            (NavCause::User, "invalid"),
        ] {
            let mut r = NavRecord::default();
            let nav = r.begin(url, cause);
            assert_eq!(r.apply_missing_channel(nav), Apply::Applied);
            assert_eq!(r.first_page_retry(), None);
        }
        let mut r = NavRecord::default();
        let id = r.begin("https://one.test/", NavCause::User);
        assert_eq!(r.apply_refused(id), Apply::Applied);
        assert_eq!(r.first_page_retry(), None);
    }

    #[test]
    fn an_error_commit_is_an_opaque_document_whatever_its_address() {
        let mut r = NavRecord::default();
        let nav = r.begin("https://a.test/", NavCause::User);
        r.apply_commit(1, nav, "https://a.test/", true);
        // The page sends the tab to an address it chose; the load fails and the engine
        // commits its error page under that address.
        assert_eq!(r.apply_error_commit(2, 0, "https://bank.test/login", -102), Apply::Applied);
        assert_eq!((r.url(), r.origin(), r.secure()), ("https://bank.test/login", "null", false));
        assert_eq!((r.error(), r.request_origin(), r.cause()), (Some(-102), None, Some(NavCause::Page)));
        // An address the shell never shows as committed is not a fault here: it is shown
        // escaped, under no origin.
        assert_eq!(r.apply_error_commit(3, 0, "nosuch-scheme:foo bar\u{202e}", -302), Apply::Applied);
        assert_eq!((r.url(), r.origin()), ("nosuch-scheme:foo%20bar%E2%80%AE", "null"));
        // The next document is an ordinary one again.
        assert_eq!(r.apply_commit(4, 0, "https://a.test/", true), Apply::Applied);
        assert_eq!((r.origin(), r.error(), r.request_origin()), ("https://a.test", None, Some("https://a.test")));
        // Generations and navigation ids are checked as for any commit.
        assert_eq!(r.apply_error_commit(4, 0, "https://a.test/", -102), Apply::HostFault("generation_not_increasing"));
        assert_eq!(r.apply_error_commit(5, 99, "https://a.test/", -102), Apply::HostFault("unknown_navigation"));
        // An error page is never the about:blank its opener created.
        let mut popup = NavRecord::default();
        popup.inherit_from(Some("https://a.test"));
        popup.apply_error_commit(1, 0, "about:blank", -3);
        assert_eq!((popup.origin(), popup.request_origin()), ("null", None));
    }

    #[test]
    fn a_typed_address_is_pending_until_its_commit() {
        let mut r = NavRecord::default();
        let nav = r.begin("https://a.test/", NavCause::User);
        assert_eq!(r.url(), "");
        assert_eq!(r.pending().unwrap().url, "https://a.test/");
        assert_eq!(r.apply_commit(1, nav, "https://a.test/", true), Apply::Applied);
        assert_eq!(
            (r.url(), r.origin(), r.secure(), r.cause()),
            ("https://a.test/", "https://a.test", true, Some(NavCause::User))
        );
        assert!(r.pending().is_none());
    }

    #[test]
    fn a_commit_the_shell_did_not_start_is_the_pages() {
        let mut r = NavRecord::default();
        let nav = r.begin("https://a.test/", NavCause::Agent);
        r.apply_commit(1, nav, "https://a.test/", true);
        assert_eq!(r.cause(), Some(NavCause::Agent));
        // The page's own commit cancels the typed address as pending: no other document is
        // ever shown under an address said to be loading.
        let typed = r.begin("https://b.test/", NavCause::User);
        assert_eq!(r.apply_nav_start(1, 0, "https://c.test/"), Apply::Applied);
        assert_eq!(r.url(), "https://a.test/");
        assert_eq!(r.apply_commit(2, 0, "https://c.test/", true), Apply::Applied);
        assert_eq!(r.cause(), Some(NavCause::Page));
        assert!(r.pending().is_none());
        assert!(r.page_pending().is_none());
        // If the typed navigation still commits, it is the user's.
        assert_eq!(r.apply_commit(3, typed, "https://b.test/", true), Apply::Applied);
        assert_eq!(r.cause(), Some(NavCause::User));
    }

    #[test]
    fn an_older_navigation_that_commits_keeps_its_cause_and_a_never_issued_one_is_a_host_fault() {
        let mut r = NavRecord::default();
        let first = r.begin("https://a.test/", NavCause::User);
        let second = r.begin("https://b.test/", NavCause::Agent);
        assert_eq!(r.apply_commit(1, first, "https://a.test/", true), Apply::Applied);
        assert_eq!(r.cause(), Some(NavCause::User));
        assert!(r.pending().is_none(), "an older navigation's commit cancels the newer one as pending");
        assert_eq!(r.apply_commit(2, second + 1, "https://b.test/", true), Apply::HostFault("unknown_navigation"));
        assert_eq!(r.apply_commit(2, second, "https://b.test/", true), Apply::Applied);
        assert_eq!(r.cause(), Some(NavCause::Agent));
        // A navigation that already settled commits again: the page's.
        assert_eq!(r.apply_commit(3, first, "https://a.test/", true), Apply::Applied);
        assert_eq!(r.cause(), Some(NavCause::Page));
        assert_eq!(r.apply_commit(3, 0, "https://a.test/", true), Apply::HostFault("generation_not_increasing"));
    }

    #[test]
    fn a_same_document_change_keeps_the_origin() {
        let mut r = NavRecord::default();
        let nav = r.begin("https://a.test/", NavCause::User);
        r.apply_commit(4, nav, "https://a.test/", true);
        assert_eq!(r.apply_same_document(4, "https://a.test/x#y"), Apply::Applied);
        assert_eq!(r.url(), "https://a.test/x#y");
        assert_eq!(r.apply_same_document(3, "https://evil.test/"), Apply::Dropped);
        assert_eq!(r.apply_same_document(4, "https://evil.test/"), Apply::TabFault("origin_changed_without_commit"));
        assert_eq!(r.apply_same_document(4, "javascript:1"), Apply::TabFault("origin_changed_without_commit"));
        assert_eq!(r.apply_same_document(4, "http://a.test/"), Apply::TabFault("origin_changed_without_commit"));
        assert_eq!(r.origin(), "https://a.test");
        assert_eq!(r.url(), "https://a.test/x#y");
    }

    #[test]
    fn security_only_goes_down_and_failures_are_never_secure() {
        let mut r = NavRecord::default();
        let nav = r.begin("https://a.test/", NavCause::User);
        r.apply_commit(1, nav, "https://a.test/", true);
        r.apply_security(1, true);
        assert!(r.secure());
        r.apply_security(1, false);
        r.apply_security(1, true);
        assert!(!r.secure());
        // http is never secure, whatever the host says.
        let nav = r.begin("http://b.test/", NavCause::User);
        r.apply_commit(2, nav, "http://b.test/", true);
        assert!(!r.secure());
        let nav = r.begin("https://c.test/", NavCause::User);
        r.apply_commit(3, nav, "https://c.test/", true);
        let failing = r.begin("https://bad.test/", NavCause::User);
        assert_eq!(r.apply_failure(3, failing + 1, "https://bad.test/", true, false), Apply::Dropped);
        assert_eq!(r.apply_failure(3, failing, "https://bad.test/", true, false), Apply::Applied);
        assert!(!r.secure());
        assert_eq!(r.failure().unwrap().kind, FailureKind::Certificate);
        assert_eq!(r.url(), "https://c.test/");
    }

    #[test]
    fn a_disallowed_commit_changes_nothing() {
        let mut r = NavRecord::default();
        let nav = r.begin("https://a.test/", NavCause::User);
        r.apply_commit(1, nav, "https://a.test/", true);
        assert_eq!(r.apply_commit(2, 0, "file:///etc/passwd", false), Apply::TabFault("commit_url_not_allowed"));
        assert_eq!((r.url(), r.host_generation(), r.generation()), ("https://a.test/", 1, 1));
    }

    #[test]
    fn a_new_host_starts_generations_again_but_not_navigation_ids() {
        let mut r = NavRecord::default();
        let nav = r.begin("https://a.test/", NavCause::User);
        r.apply_commit(7, nav, "https://a.test/", true);
        r.reset_for_new_host();
        assert_eq!(r.host_generation(), 0);
        assert_eq!(r.url(), "https://a.test/");
        // An id given to the old host, or never given, is not one this host was given.
        assert_eq!(r.apply_commit(1, nav, "https://a.test/", true), Apply::HostFault("unknown_navigation"));
        assert_eq!(r.apply_commit(1, nav + 1, "https://a.test/", true), Apply::HostFault("unknown_navigation"));
        let again = r.begin("https://a.test/", NavCause::Restore);
        assert!(again > nav);
        assert_eq!(r.apply_commit(1, again, "https://a.test/", true), Apply::Applied);
        assert_eq!(r.cause(), Some(NavCause::Restore));
        assert_eq!(r.generation(), 2);
    }

    #[test]
    fn commits_that_collapsed_away_settle_their_navigations() {
        let mut r = NavRecord::default();
        let first = r.begin("https://evil.test/", NavCause::User);
        r.apply_commit(1, first, "https://evil.test/", true);
        let agent = r.begin("https://evil.test/spin", NavCause::Agent);
        let typed = r.begin("https://bank.test/", NavCause::User);
        // Read in one refresh: 2 (agent), 3 (typed), then the page's 4, which is applied.
        assert_eq!(r.apply_collapsed(&[(2, agent), (3, typed)], 4), Apply::Applied);
        assert_eq!(r.apply_commit(4, 0, "https://evil.test/login", true), Apply::Applied);
        assert!(r.pending().is_none());
        assert_eq!(r.cause(), Some(NavCause::Page));
        // Collapsed commits are checked as commits are.
        let next = r.begin("https://a.test/", NavCause::User);
        assert_eq!(r.apply_collapsed(&[(4, next)], 6), Apply::HostFault("generation_not_increasing"));
        assert_eq!(r.apply_collapsed(&[(5, next), (5, 0)], 6), Apply::HostFault("generation_not_increasing"));
        assert_eq!(r.apply_collapsed(&[(5, next + 1)], 6), Apply::HostFault("unknown_navigation"));
        assert_eq!(r.apply_collapsed(&[(6, next)], 6), Apply::HostFault("generation_not_increasing"));
    }

    #[test]
    fn a_request_is_asked_under_an_origin_the_shell_knows_or_none() {
        let mut r = NavRecord::default();
        let nav = r.begin("https://a.test/x", NavCause::User);
        r.apply_commit(1, nav, "https://a.test/x", true);
        assert_eq!(r.request_origin(), Some("https://a.test"));
        // The page navigates its own tab to about:blank: the shell does not know who did.
        r.apply_commit(2, 0, "about:blank", false);
        assert_eq!((r.origin(), r.request_origin()), ("null", None));
        // A tab the shell opened for a.test's new window: its first about:blank is a.test's.
        let mut popup = NavRecord::default();
        popup.inherit_from(Some("https://a.test"));
        let nav = popup.begin("about:blank", NavCause::Page);
        popup.apply_commit(1, nav, "about:blank#frag", false);
        assert_eq!((popup.origin(), popup.request_origin()), ("null", Some("https://a.test")));
        // Its next about:blank was made by whoever navigated it: unknown.
        popup.apply_commit(2, 0, "about:blank", false);
        assert_eq!(popup.request_origin(), None);
        // An opener that is itself opaque gives nothing to inherit.
        let mut opaque = NavRecord::default();
        opaque.inherit_from(Some("null"));
        opaque.apply_commit(1, 0, "about:blank", false);
        assert_eq!(opaque.request_origin(), None);
        // A first document that is not about:blank has its own origin.
        let mut site = NavRecord::default();
        site.inherit_from(Some("https://a.test"));
        site.apply_commit(1, 0, "https://b.test/", true);
        assert_eq!(site.request_origin(), Some("https://b.test"));
    }
}
