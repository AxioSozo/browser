//! Transactional engine switches to and from Gecko on macOS.
//! A hidden Gecko target can commit, but cannot paint. Exchange its strip
//! position only after commit and keep the original bound until presentation.
use super::{Engine, NavCause, SlotKey, TabId, engine_label};
use native_shell::Binding;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(8);

pub(super) struct Pending {
    old: TabId,
    original: Binding,
    generation: u64,
    new: TabId,
    destination: &'static str,
    candidate: Option<Binding>,
    url: String,
    // Only a new request from the shell may change the expected destination.
    // The original tab is always checked against its own unchanged URL.
    requested: Option<String>,
    first_uncovered: Option<(u64, u64)>,
    started: Instant,
    shown: bool,
}

enum Step {
    Wait,
    Show,
    Finish,
    Abandon,
    Cancel(&'static str),
}

impl Pending {
    fn step(&mut self, engine: &Engine) -> Step {
        let browser = engine.browser();
        let selected = if self.shown { self.new } else { self.old };
        if browser.visible() != Some(selected) {
            return Step::Abandon;
        }
        let Some(source) = browser.tab(self.old) else {
            return Step::Abandon;
        };
        if source.nav.generation() != self.generation
            || source.nav.url() != self.url
            || source.nav.pending().is_some()
            || source.nav.page_pending().is_some()
        {
            return Step::Abandon;
        }
        if source.binding != Some(self.original) || source.panel.is_some() {
            return Step::Cancel("The original host became unavailable");
        }
        if self.started.elapsed() >= LIMIT {
            return Step::Cancel("The page was not presented in time");
        }
        let Some(t) = browser.tab(self.new) else {
            return Step::Abandon;
        };
        if t.panel.is_some()
            || t.hung
            || t.quiet
            || t.nav.failure().is_some()
            || t.nav.error().is_some()
        {
            return Step::Cancel("The page could not be loaded");
        }
        if self.candidate.is_some() && self.candidate != t.binding {
            return Step::Cancel("The destination binding changed");
        }
        self.candidate = t.binding;
        let Some(binding) = self.candidate else {
            return Step::Wait;
        };
        if t.nav.generation() == 0 || t.nav.pending().is_some() {
            self.first_uncovered = None;
            return Step::Wait;
        }
        // Only the requested address is eligible. No error page,
        // initial blank document, or redirected target can replace the source.
        let generation = t.nav.host_generation();
        let expected = self.requested.as_ref().unwrap_or(&self.url);
        let frames = self.destination != "webkit";
        if generation == 0
            || (self.destination == "gecko" && generation < 2)
            || t.nav.url() != expected
            || t.nav.cause() != Some(NavCause::User)
        {
            return Step::Cancel("The destination document changed unexpectedly");
        }
        if !frames && t.layer.is_none() {
            return Step::Wait;
        }
        if !self.shown {
            return Step::Show;
        }
        let compositor = engine.compositor();
        let Some(report) = compositor.last_report() else {
            return Step::Wait;
        };
        let matching = t.visible
            && t.accepts_input()
            && t.cover.painted()
            && t.cover.generation() == generation
            && report.selected == Some(self.new)
            && !report.covered
            && report.address == *expected
            && report.target == Some(binding.target)
            && if frames {
                report.remote.is_none()
                    && report.content.is_some_and(|(target, frame, pair)| {
                        target == binding.target && frame > 0 && pair == (generation, generation)
                    })
                    && compositor
                        .stats()
                        .presented
                        .iter()
                        .any(|&(_, target, pair, _)| {
                            target == binding.target && pair == (generation, generation)
                        })
            } else {
                report.content.is_none()
                    && !compositor.resizing(browser.shell())
                    && t.layer.as_ref().is_some_and(|layer| {
                        layer.context_id != 0 && report.remote == Some(layer.context_id)
                    })
            };
        if !matching {
            self.first_uncovered = None;
            return Step::Wait;
        }
        // A remote-layer transaction may be reused until a later layout
        // change. Wait for the first matching uncovered scene, not the
        // latest identical report, which may have no new display tick.
        if self.first_uncovered.is_none_or(|(g, _)| g != generation) {
            self.first_uncovered = Some((generation, report.txn));
        }
        if self
            .first_uncovered
            .is_some_and(|(_, txn)| compositor.has_presented(txn))
        {
            Step::Finish
        } else {
            Step::Wait
        }
    }
}

impl Engine {
    pub fn reopen_pending(&self) -> bool {
        self.reopen.is_some()
    }

    pub(crate) fn reopen_destination(&self) -> Option<(&'static str, TabId)> {
        self.reopen.as_ref().map(|p| (p.destination, p.new))
    }

    pub(super) fn before_reopen_frame(&mut self) -> bool {
        // Stopped/Reaped starts all waiting loads inside frame(). Remove a
        // withdrawn, still unbound candidate before that can start a host.
        // An unbound target can only wait, cancel or be abandoned.
        if self
            .reopen
            .as_ref()
            .is_some_and(|p| !p.shown && self.browser.shell().waiting_for_host(p.new).is_some())
        {
            return self.poll_reopen();
        }
        // Observe the shell's request before frame() can consume its reply.
        // A renderer's address change alone never authorizes a different URL.
        if let Some(p) = self.reopen.as_mut()
            && p.shown
            && self.browser.visible() == Some(p.new)
            && let Some(n) = self.browser.tab(p.new).and_then(|t| t.nav.pending())
            && n.cause == NavCause::User
            && n.nav > 1
        {
            if p.requested.as_deref() != Some(n.url.as_str()) {
                p.requested = Some(n.url.clone());
            }
            p.first_uncovered = None;
        }
        false
    }

    pub(super) fn prepare_reopen(
        &mut self,
        old: TabId,
        url: String,
        destination: &'static str,
    ) -> Result<TabId, String> {
        if !self.engines.iter().any(|e| e.name == destination) {
            return Err(format!(
                "{} is unavailable in this window",
                engine_label(destination)
            ));
        }
        let t = self.browser.tab(old).ok_or("Missing source tab")?;
        if !t.accepts_input() || t.nav.pending().is_some() || t.nav.page_pending().is_some() {
            return Err("Wait for the current page to finish opening".into());
        }
        let original = t.binding.ok_or("Missing source host")?;
        let generation = t.nav.generation();
        let slot = SlotKey {
            engine: destination.into(),
            identity: t.slot.identity,
        };
        self.failures.retain(|(e, _)| *e != destination);
        let new = self.browser.begin_reopen(old, slot, &url).map_err(|_| {
            let reason = format!("{} could not start a new tab", engine_label(destination));
            self.failures.push((destination, reason.clone()));
            reason
        })?;
        self.reopen = Some(Pending {
            old,
            original,
            generation,
            new,
            destination,
            candidate: None,
            url,
            requested: None,
            first_uncovered: None,
            started: Instant::now(),
            shown: false,
        });
        Ok(new)
    }

    fn exchange_pages(&mut self, from: TabId, to: TabId) -> bool {
        let result = self.browser.exchange_reopen(from, to);
        // Browser follows strip changes even if the visibility notification fails.
        if self.browser.strip().space_of(to).is_some() {
            if let Some((tabs, percent)) = self.split_width {
                self.split_width = Some((tabs.map(|id| if id == from { to } else { id }), percent));
            }
            self.sync_view();
        }
        result.is_ok()
    }

    fn retire_page(&mut self, id: TabId) {
        if self.browser.tab(id).is_some() && self.browser.retire_unlisted(id).is_err() {
            self.events
                .push("reopen: refused to retire a listed page".into());
        }
    }

    pub(super) fn poll_reopen(&mut self) -> bool {
        let Some(mut pending) = self.reopen.take() else {
            return false;
        };
        let reason = match pending.step(self) {
            Step::Wait => {
                self.reopen = Some(pending);
                return false;
            }
            Step::Show if self.exchange_pages(pending.old, pending.new) => {
                pending.shown = true;
                self.reopen = Some(pending);
                return true;
            }
            Step::Finish => {
                self.browser.end_reopen(pending.new, true);
                self.retire_page(pending.old);
                return true;
            }
            Step::Abandon => None,
            Step::Cancel(reason) => Some(reason),
            Step::Show => Some("The destination tab could not be shown"),
        };

        // Preserve the actual selection and tab order if the user moved on.
        // Never recreate a tab the user explicitly closed.
        let listed = self.browser.strip().space_of(pending.new).is_some();
        if listed {
            self.exchange_pages(pending.new, pending.old);
        }
        self.browser.end_reopen(pending.new, false);
        if self.browser.strip().space_of(pending.new).is_none() {
            self.retire_page(pending.new);
        }
        if self.browser.strip().space_of(pending.old).is_none() {
            self.retire_page(pending.old);
        }
        self.failures.retain(|(e, _)| *e != pending.destination);
        if let Some(reason) = reason {
            self.failures.push((pending.destination, reason.into()));
        }
        true
    }
}
