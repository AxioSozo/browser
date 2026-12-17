//! The lifecycle rule (contract §21.9): the shell, not the host, decides when a hidden tab
//! is frozen. A host reports what it sees (`lifecycle`: its state, the mandatory awake
//! reasons, whether it can freeze the target at all); the shell sends `freeze` when the tab
//! has been hidden for [`LifeRule::freeze_after`] and nothing holds it; the host freezes
//! with its engine's own mechanism, or refuses with a reason.
//!
//! States: *running* (shown), *background* (hidden, running, throttled by the engine) and
//! *frozen*. What holds a hidden tab in background:
//! - a reason its host reports (audio, capture, a connection, a request its engine's freeze
//!   would end, a question to the user): for as long as the host reports it;
//! - `loading`: each load for at most [`LifeRule::load_bound`] after the shell first saw it
//!   (a new load, reported after one that ended, gets its own bound: a page that reloads or
//!   navigates itself while hidden is not frozen in its new document's first moments,
//!   recheck finding 6). A load past the bound is a hanging subresource, a long poll or a
//!   page that never finishes (review finding 5); a host whose freeze would end the load
//!   refuses, so the tab stays in background (throttled by its engine, not stopped);
//! - an agent's hold on the tab ([`crate::Shell::set_agent_hold`]; a navigation or reload
//!   with the agent's cause takes it): until the agent releases it;
//! - the shell's own state: a prompt on screen, the front end's exemption, a navigation of
//!   the shell's in progress, a host that never said it can freeze.
//!
//! A host that does not answer a `freeze` within [`LifeRule::recheck`] is asked again each
//! recheck, and the tab shows as background with a silent host ([`Life::host_silent`]).
//!
//! This is not I4 (a tab restored from a snapshot runs nothing until shown or acted on).

use std::time::{Duration, Instant};

use native_engine::schema::{Awake, FreezeRefusal, LifeState};

/// The shell's lifecycle timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LifeRule {
    /// Hidden this long with nothing holding it: frozen. `None`: never frozen.
    pub freeze_after: Option<Duration>,
    /// `loading` holds a hidden tab at most this long (§21.9 item 4). 10 s: most document
    /// loads end well inside it (a slow page's load event comes in 3 to 10 s); past it the
    /// load is a hanging frame or image, a long poll or a stream, which the page could
    /// otherwise use to never be frozen.
    pub load_bound: Duration,
    /// After a refusal, or while held by a reason, the shell asks again at most this often.
    pub recheck: Duration,
}

impl Default for LifeRule {
    fn default() -> Self {
        LifeRule {
            freeze_after: Some(Duration::from_secs(2)),
            load_bound: Duration::from_secs(10),
            recheck: Duration::from_secs(10),
        }
    }
}

/// A tab's lifecycle as the shell knows it. Read-only outside the shell.
#[derive(Clone, Debug, Default)]
pub struct Life {
    /// What the host last reported: `None` before its first `lifecycle`.
    pub state: Option<LifeState>,
    /// The host's awake reasons, last reported.
    pub awake: Vec<Awake>,
    /// The host can freeze this target and sees every mandatory reason. False until it
    /// says so: a host that never reports is never asked to freeze.
    pub freezable: bool,
    /// The host's last refusal.
    pub refused: Option<FreezeRefusal>,
    /// An agent holds the tab: it stays running (background when hidden) until released.
    pub agent_hold: bool,
    pub(crate) hidden_since: Option<Instant>,
    pub(crate) loading_since: Option<Instant>,
    /// The freeze state last sent to the host, if any.
    pub(crate) sent: Option<bool>,
    pub(crate) refused_at: Option<Instant>,
    /// When the host last reported: its reasons hold for `recheck` from then. After that the
    /// shell asks again and the host answers with what holds now (a reason that ended without
    /// an event, such as sound that stopped, does not keep the tab running for good).
    pub(crate) reported_at: Option<Instant>,
    /// When the shell last asked for a freeze, while that ask is unanswered.
    pub(crate) asked_at: Option<Instant>,
    /// The freeze state last sent, answered or not (a thaw is owed for a `true`).
    pub(crate) last_sent: Option<bool>,
    /// The host did not answer the last `freeze` within `recheck` (recheck finding 7).
    pub(crate) silent: bool,
}

/// What holds a tab in background, beyond the host's reasons (the shell's own state).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShellHold {
    pub visible: bool,
    pub exempt: bool,
    pub prompt: bool,
    /// The shell's own navigation in progress, or no document committed.
    pub navigating: bool,
}

impl Life {
    /// The binding changed (new target): nothing the old host said applies.
    pub(crate) fn reset(&mut self) {
        let hold = self.agent_hold;
        *self = Life { agent_hold: hold, ..Life::default() };
    }

    /// A `lifecycle` event of the target's committed document.
    pub(crate) fn report(
        &mut self,
        state: LifeState,
        awake: Vec<Awake>,
        freezable: bool,
        refused: Option<FreezeRefusal>,
        now: Instant,
    ) {
        // A new load (none was reported before it) gets its own bound.
        if awake.contains(&Awake::Loading) && !self.awake.contains(&Awake::Loading) {
            self.loading_since = None;
        }
        self.asked_at = None;
        self.silent = false;
        if refused.is_some() {
            self.refused_at = Some(now);
            self.last_sent = None;
            if self.sent == Some(true) {
                self.sent = None;
            }
        }
        if state != LifeState::Frozen && self.sent == Some(true) && refused.is_none() {
            // The host thawed by itself (shown, or acted on): the shell's ask is spent.
            self.sent = None;
        }
        self.reported_at = Some(now);
        self.state = Some(state);
        self.awake = awake;
        self.freezable = freezable;
        self.refused = refused;
    }

    /// The host did not answer the shell's last `freeze` (the front end shows the tab as
    /// "background (host silent)"); the shell keeps asking each recheck.
    pub fn host_silent(&self) -> bool {
        self.silent
    }

    /// Why the tab must not be frozen now, if anything (for the front end and tests).
    pub fn held_by(&self, hold: ShellHold, rule: &LifeRule, now: Instant) -> Option<&'static str> {
        if hold.visible {
            return Some("visible");
        }
        if rule.freeze_after.is_none() {
            return Some("rule");
        }
        if !self.freezable {
            return Some("unsupported");
        }
        if self.agent_hold {
            return Some("agent");
        }
        if hold.exempt {
            return Some("exempt");
        }
        if hold.prompt {
            return Some("question");
        }
        if hold.navigating {
            return Some("loading");
        }
        let fresh = self.reported_at.is_some_and(|at| now.saturating_duration_since(at) < rule.recheck);
        for reason in &self.awake {
            match reason {
                Awake::Loading => {
                    let since = self.loading_since.unwrap_or(now);
                    if now.saturating_duration_since(since) < rule.load_bound {
                        return Some("loading");
                    }
                }
                other if fresh => return Some(other.name()),
                _ => {}
            }
        }
        None
    }

    /// One refresh: what to send, if anything (`Some(true)`: freeze, `Some(false)`: thaw).
    pub(crate) fn step(&mut self, hold: ShellHold, rule: &LifeRule, now: Instant) -> Option<bool> {
        if hold.visible {
            self.hidden_since = None;
            self.loading_since = None;
        } else {
            self.hidden_since.get_or_insert(now);
            // Per load: `report` clears it when a new load is reported.
            if self.awake.contains(&Awake::Loading) {
                self.loading_since.get_or_insert(now);
            }
        }
        let held = self.held_by(hold, rule, now).is_some();
        let hidden_long = match (self.hidden_since, rule.freeze_after) {
            (Some(since), Some(after)) => now.saturating_duration_since(since) >= after,
            _ => false,
        };
        let backoff = self.refused_at.is_some_and(|at| now.saturating_duration_since(at) < rule.recheck);
        let want = !held && hidden_long;
        // An unanswered ask: the host is silent; ask again each recheck.
        let unanswered = self.sent == Some(true)
            && self.state != Some(LifeState::Frozen)
            && self.asked_at.is_some_and(|at| now.saturating_duration_since(at) >= rule.recheck);
        if unanswered {
            self.silent = true;
        }
        if want && (unanswered || (self.sent != Some(true) && self.state != Some(LifeState::Frozen) && !backoff)) {
            self.sent = Some(true);
            self.last_sent = Some(true);
            self.asked_at = Some(now);
            return Some(true);
        }
        // Before showing, a freeze whose answer may have crossed an older report is undone too.
        let owed = self.sent == Some(true)
            || self.state == Some(LifeState::Frozen)
            || (hold.visible && self.last_sent == Some(true));
        if !want && owed && self.sent != Some(false) {
            self.sent = Some(false);
            self.last_sent = Some(false);
            self.asked_at = None;
            return Some(false);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hidden() -> ShellHold {
        ShellHold::default()
    }

    fn ready() -> Life {
        let mut life = Life::default();
        life.report(LifeState::Background, vec![], true, None, Instant::now());
        life
    }

    #[test]
    fn a_quiet_hidden_tab_is_frozen_after_the_grace_once() {
        let rule = LifeRule::default();
        let t0 = Instant::now();
        let mut life = ready();
        assert_eq!(life.step(hidden(), &rule, t0), None);
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_millis(1999)), None);
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(2)), Some(true));
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(3)), None);
        life.report(LifeState::Frozen, vec![], true, None, t0 + Duration::from_secs(3));
        let shown = ShellHold { visible: true, ..hidden() };
        assert_eq!(life.step(shown, &rule, t0 + Duration::from_secs(4)), Some(false));
        assert_eq!(life.step(shown, &rule, t0 + Duration::from_secs(5)), None);
    }

    #[test]
    fn a_host_that_never_said_it_can_freeze_is_never_asked() {
        let rule = LifeRule::default();
        let t0 = Instant::now();
        let mut life = Life::default();
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(60)), None);
        life.report(LifeState::Background, vec![], false, None, t0);
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(120)), None);
    }

    #[test]
    fn every_reason_but_loading_holds_and_is_asked_again_each_recheck() {
        let rule = LifeRule::default();
        for reason in [
            Awake::Audio,
            Awake::Capture,
            Awake::Connection,
            Awake::Request,
            Awake::Question,
            Awake::Worker,
            Awake::SharedState,
        ] {
            let t0 = Instant::now();
            let at = |s: u64| t0 + Duration::from_secs(s);
            let mut life = ready();
            life.report(LifeState::Background, vec![reason], true, None, t0);
            life.step(hidden(), &rule, t0);
            assert_eq!(life.step(hidden(), &rule, at(9)), None, "{reason:?}");
            assert_eq!(life.held_by(hidden(), &rule, at(9)), Some(reason.name()));
            // Ten seconds on the shell asks again; the host still sees it and refuses.
            assert_eq!(life.step(hidden(), &rule, at(10)), Some(true), "{reason:?}");
            life.report(LifeState::Background, vec![reason], true, Some(FreezeRefusal::Awake), at(10));
            for s in 11..20 {
                assert_eq!(life.step(hidden(), &rule, at(s)), None, "{reason:?} at {s}");
            }
            assert_eq!(life.step(hidden(), &rule, at(20)), Some(true), "{reason:?}");
            // The reason ended without an event (sound stopped): this ask freezes it.
            life.report(LifeState::Frozen, vec![], true, None, at(20));
            assert_eq!(life.step(hidden(), &rule, at(21)), None);
        }
    }

    #[test]
    fn loading_holds_for_the_bound_only() {
        let rule = LifeRule::default();
        let t0 = Instant::now();
        let mut life = ready();
        life.report(LifeState::Background, vec![Awake::Loading], true, None, t0);
        assert_eq!(life.step(hidden(), &rule, t0), None);
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(9)), None);
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(10)), Some(true));
    }

    #[test]
    fn each_new_load_gets_its_own_bound_and_a_continuing_one_does_not() {
        let rule = LifeRule::default();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut life = ready();
        life.report(LifeState::Background, vec![Awake::Connection, Awake::Loading], true, None, at(0));
        life.step(hidden(), &rule, at(0));
        // The same load reported again (another reason changed) keeps its start.
        life.report(LifeState::Background, vec![Awake::Loading], true, None, at(5_000));
        assert_eq!(life.step(hidden(), &rule, at(9_999)), None);
        assert_eq!(life.held_by(hidden(), &rule, at(10_000)), None);
        // It ended; a second load (the page reloads itself) is held for its own bound.
        life.report(LifeState::Background, vec![Awake::Connection], true, None, at(10_000));
        life.report(LifeState::Background, vec![Awake::Loading], true, None, at(30_000));
        assert_eq!(life.step(hidden(), &rule, at(30_000)), None);
        assert_eq!(life.held_by(hidden(), &rule, at(39_999)), Some("loading"));
        assert_eq!(life.held_by(hidden(), &rule, at(40_000)), None);
    }

    #[test]
    fn a_host_that_never_answers_is_asked_again_and_shown_silent() {
        let rule = LifeRule::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut life = ready();
        life.step(hidden(), &rule, at(0));
        assert_eq!(life.step(hidden(), &rule, at(2)), Some(true));
        assert!(!life.host_silent());
        assert_eq!(life.step(hidden(), &rule, at(11)), None);
        assert_eq!(life.step(hidden(), &rule, at(12)), Some(true), "asked again after a recheck without an answer");
        assert!(life.host_silent());
        assert_eq!(life.step(hidden(), &rule, at(22)), Some(true));
        life.report(LifeState::Frozen, vec![], true, None, at(23));
        assert!(!life.host_silent());
        assert_eq!(life.step(hidden(), &rule, at(40)), None);
    }

    #[test]
    fn a_report_that_crossed_the_freeze_does_not_cost_the_thaw() {
        let rule = LifeRule::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut life = ready();
        life.step(hidden(), &rule, at(0));
        assert_eq!(life.step(hidden(), &rule, at(2)), Some(true));
        // A report sent before the host saw the freeze arrives after it.
        life.report(LifeState::Background, vec![], true, None, at(2));
        let shown = ShellHold { visible: true, ..hidden() };
        assert_eq!(life.step(shown, &rule, at(3)), Some(false));
    }

    #[test]
    fn an_agent_hold_keeps_it_running_until_released() {
        let rule = LifeRule::default();
        let t0 = Instant::now();
        let mut life = ready();
        life.agent_hold = true;
        life.step(hidden(), &rule, t0);
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(600)), None);
        life.agent_hold = false;
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(601)), Some(true));
    }

    #[test]
    fn a_reason_that_appears_while_asked_thaws_and_a_refusal_backs_off() {
        let rule = LifeRule::default();
        let t0 = Instant::now();
        let mut life = ready();
        life.step(hidden(), &rule, t0);
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(2)), Some(true));
        // The host refuses: a connection it saw at the freeze.
        life.report(
            LifeState::Background,
            vec![Awake::Connection],
            true,
            Some(FreezeRefusal::Awake),
            t0 + Duration::from_secs(2),
        );
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(3)), None);
        // The connection closed: asked again only after the recheck.
        life.report(LifeState::Background, vec![], true, None, t0 + Duration::from_secs(4));
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(5)), None);
        assert_eq!(life.step(hidden(), &rule, t0 + Duration::from_secs(12)), Some(true));
        // Frozen, then the shell's own state holds it (a prompt): thawed.
        life.report(LifeState::Frozen, vec![], true, None, t0 + Duration::from_secs(12));
        let prompt = ShellHold { prompt: true, ..hidden() };
        assert_eq!(life.step(prompt, &rule, t0 + Duration::from_secs(13)), Some(false));
    }
}
