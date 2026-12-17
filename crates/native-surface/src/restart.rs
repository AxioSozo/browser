//! Restart after a failed channel (contract §15): the crash-loop limit and the restore
//! plan. Platform-neutral bookkeeping; spawning, killing and reaping stay with the shell's
//! process supervisor.
//!
//! - **Strikes, not a rate.** Every automatic restart is a strike, and so is a host an
//!   agent's load starts after a failure. A long healthy run of the host
//!   ([`RestartLimits::healthy_run_ns`]) removes **one** strike; only the user's reload of
//!   one of the slot's tabs removes all. After [`RestartLimits::max_strikes`] strikes the
//!   slot starts no host until the user reloads a tab: neither the shell nor an agent can.
//!   A host that dies every 21 s is restarted three times; a patient page that fails right
//!   after each healthy run gets at most one restart per healthy run, 6 an hour, whether
//!   the shell or an agent starts the hosts.
//! - **Reaped first.** A replacement starts only after the old host was reaped. A host that
//!   did not exit by the reap deadline leaves the slot waiting for the user.
//! - **Restore plan.** Only a failure that names one tab reloads anything automatically:
//!   the visible tabs it did not name, as a *restore* (no user gesture, not typed, contract
//!   §15.5), and only on a host that can load one. Hidden tabs load when the user selects
//!   them or an agent explicitly navigates or reloads them (I4). A crash or a hang names no
//!   tab, so after one every tab keeps its panel.

/// Defaults of the crash-loop limit (contract §15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestartLimits {
    /// Strikes at which the slot waits for the user.
    pub max_strikes: u32,
    /// A host that ran this long before failing has one strike removed.
    pub healthy_run_ns: u64,
}

impl Default for RestartLimits {
    fn default() -> Self {
        RestartLimits { max_strikes: 3, healthy_run_ns: 600_000_000_000 }
    }
}

/// Who can cause a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// A crash, a hang, a fence deadline, or a budget a page drives through an honest
    /// host. Restarted automatically within the strike limit.
    PageCausable,
    /// A malformed message or a step the state machine forbids: only a broken or
    /// compromised host sends one. Never restarted automatically.
    HostFault,
}

impl FailureKind {
    /// Classifies a receiver failure reason (`state::Failure`, transport reasons, and the
    /// transport's `host_died`).
    pub fn of(reason: &str) -> FailureKind {
        match reason {
            "host_died" | "host_unresponsive" | "connect_timeout" | "fence_timeout" | "flood" | "frame_rate"
            | "host_not_draining" => FailureKind::PageCausable,
            _ => FailureKind::HostFault,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// A new host may start automatically (new channel, new target ids) for the tabs that
    /// [`restore_plan`] loads; call [`HostSlot::started`] with [`Start::Automatic`].
    Restart,
    /// No automatic start. A host starts for the user's reload of one of this slot's tabs,
    /// or for an agent's explicit load while [`HostSlot::may_start`] allows it.
    WaitForUser,
}

/// Why a host of the slot starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// The shell restarts it after a failure ([`Decision::Restart`]): one strike.
    Automatic,
    /// An agent's explicit navigation or reload of one of the slot's tabs. After a failure
    /// it costs one strike, like an automatic restart; it clears none.
    Agent,
    /// The user's reload, navigation or selection of one of the slot's tabs, or the user
    /// opening the slot's first tab: clears every strike.
    User,
}

/// The restart state of one host slot (one engine and identity).
#[derive(Clone, Debug)]
pub struct HostSlot {
    limits: RestartLimits,
    strikes: u32,
    started_ns: Option<u64>,
    /// The slot's last host failed (and no host started since).
    after_failure: bool,
    /// The last failed host was not reaped in time: only the user starts another.
    unreaped: bool,
}

impl HostSlot {
    pub fn new(limits: RestartLimits) -> HostSlot {
        HostSlot { limits, strikes: 0, started_ns: None, after_failure: false, unreaped: false }
    }

    /// Whether a host may start now for `by`. The user may always start one; the shell
    /// only on [`Decision::Restart`]; an agent while the strikes allow it and the last
    /// host was reaped.
    pub fn may_start(&self, by: Start) -> bool {
        match by {
            Start::User => true,
            Start::Automatic | Start::Agent => {
                !self.after_failure || (!self.unreaped && self.strikes < self.limits.max_strikes)
            }
        }
    }

    /// A host of this slot was started. [`Start::Automatic`] costs one strike, and so does
    /// [`Start::Agent`] after a failure; [`Start::User`] after a failure clears them all.
    pub fn started(&mut self, now_ns: u64, by: Start) {
        match by {
            Start::Automatic => self.strikes += 1,
            Start::Agent if self.after_failure => self.strikes += 1,
            Start::Agent => {}
            Start::User => self.user_reloaded(),
        }
        self.after_failure = false;
        self.unreaped = false;
        self.started_ns = Some(now_ns);
    }

    /// The host exited without a failure (its last tab closed). A healthy run still removes
    /// one strike.
    pub fn exited(&mut self, now_ns: u64) {
        let ran = self.started_ns.take().map(|started| now_ns.saturating_sub(started));
        if ran.is_some_and(|ran| ran >= self.limits.healthy_run_ns) {
            self.strikes = self.strikes.saturating_sub(1);
        }
    }

    /// The host failed. `reaped`: the old host's process was reaped within the deadline.
    /// A run of at least [`RestartLimits::healthy_run_ns`] removes one strike.
    pub fn failed(&mut self, now_ns: u64, kind: FailureKind, reaped: bool) -> Decision {
        self.exited(now_ns);
        self.after_failure = true;
        self.unreaped = !reaped;
        if !reaped || kind == FailureKind::HostFault || self.strikes >= self.limits.max_strikes {
            return Decision::WaitForUser;
        }
        Decision::Restart
    }

    /// The user reloaded, navigated or selected one of this slot's tabs. Only the user
    /// clears strikes: an agent's load does not (it costs one when it starts a host after
    /// a failure), and an agent's other actions are not loads at all.
    pub fn user_reloaded(&mut self) {
        self.strikes = 0;
    }

    pub fn strikes(&self) -> u32 {
        self.strikes
    }
}

/// A tab of the failed host, as the shell saw it at the failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabAtFailure {
    pub target: u64,
    pub visible: bool,
    /// The failure names this tab (`Receiver::failed_target`, or the control channel's
    /// equivalent). The name is the host's own word: a courtesy of an honest host.
    pub caused: bool,
}

/// The navigation cause the shell sends with a load (contract §15.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// The shell's automatic reload after an engine restart: no user gesture, cross-site
    /// initiator, not typed. Only on a host that declares `restore: full`.
    Restore,
    /// The user chose this tab or address in shell UI: typed, a bookmark, the reload
    /// button, or selecting a discarded or session-restored tab.
    User,
    /// An agent's explicit navigation or reload of this tab: not typed, no user gesture.
    Agent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabPlan {
    /// Load the last committed address now, with this cause.
    Load(Cause),
    /// Unloaded until the user selects it or an agent explicitly navigates or reloads it
    /// (then [`Cause::User`] or [`Cause::Agent`]; I4).
    WhenShown,
    /// The panel stays until the user (or an agent, explicitly) reloads this tab.
    Panel,
}

/// Which tab loads what when the slot's host fails and starts again, automatically or for
/// `reloaded` (the tab and the cause of its reload). `restore_full`: the host can load a
/// [`Cause::Restore`]. Only a failure that names exactly one tab reloads others
/// automatically; if no tab loads now, the shell starts no host.
pub fn restore_plan(tabs: &[TabAtFailure], restore_full: bool, reloaded: Option<(u64, Cause)>) -> Vec<(u64, TabPlan)> {
    let named = tabs.iter().filter(|tab| tab.caused).count() == 1;
    tabs.iter()
        .map(|tab| {
            let plan = match reloaded {
                Some((target, cause)) if target == tab.target => TabPlan::Load(cause),
                _ if !named || tab.caused => TabPlan::Panel,
                _ if tab.visible && restore_full => TabPlan::Load(Cause::Restore),
                _ if tab.visible => TabPlan::Panel,
                _ => TabPlan::WhenShown,
            };
            (tab.target, plan)
        })
        .collect()
}
