//! The engine supervisor: starts hosts from their pin, watches them, and ends, kills and
//! reaps them (contract §15). Engine-neutral: a host slot is an engine name and an identity
//! (one host per identity and engine, §16).
//!
//! The shell's thread calls [`Supervisor::poll`] (once per display refresh, and when
//! [`Supervisor::wait`] returns) and never waits on a host. Per host there are three
//! threads: the channel's reader and writer, and the exit watcher.
//!
//! - **Start** ([`Supervisor::ensure_host`]): the pin is checked, the profile's preference
//!   files are rewritten, and the host is spawned with a built environment, `/dev/null` on
//!   0 and 1, its log on 2, the channel on 3 and nothing else. The first command is `init`
//!   with a fresh token; every other command waits until the host is **ready**.
//! - **Ready**: the host's hello carried the token, the pid `posix_spawn` returned and the
//!   protocol; it names the pinned engine and build and the presentation the shell chose;
//!   and, where the slot requires a sandbox, the **kernel** says the process is sandboxed
//!   ([`crate::sandbox`]), whatever the hello says. A host that is not ready by then never
//!   received an address.
//! - **Failure**: the channel's first reason, a deadline (`connect_timeout`,
//!   `host_unresponsive`), the process's exit (`host_died`), or a fault the shell found
//!   ([`Supervisor::fail_host`]). The host is killed at once and stays in the supervisor
//!   until its reap is seen; no replacement starts before that (`Refusal::Reaping`).
//! - **Strikes** (§15.2): [`native_surface::restart::HostSlot`], the reference.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use native_surface::restart::{Decision, FailureKind, HostSlot, RestartLimits, Start};
use serde_json::{json, Value};

use crate::channel::{Channel, ChannelConfig, Counters, Wake};
use crate::pin::{self, Pin, Variant};
use crate::process::{Boundary, HostProcess};
use crate::sandbox::{self, Mark};
use crate::schema::{Event, Hello, Presentation, RequestKind, PROTOCOL};
use crate::sys;

/// Who a load is for (contract §15.5): the navigation cause the shell sends.
pub use native_surface::restart::Cause;

#[derive(Clone, Debug)]
pub struct SupervisorConfig {
    pub channel: ChannelConfig,
    /// hello within this time of the spawn (§15: 5 s).
    pub hello_deadline: Duration,
    /// No heartbeat for this long: "not responding", shown over the host's tabs.
    pub quiet_notice: Duration,
    /// No heartbeat for this long: killed (`host_unresponsive`; §15: at least every 5 s).
    pub quiet_kill: Duration,
    /// A killed host not reaped by then: the slot waits for the user (`reap_timeout`).
    pub reap_deadline: Duration,
    /// A host asked to quit is killed after this.
    pub stop_grace: Duration,
    pub restart: RestartLimits,
    /// Test only: accept hosts whose hello says `test_hooks` and pins of variant `test`.
    pub allow_test_hosts: bool,
    /// The folder a sandboxed host's profile must refuse to read (the user's home).
    pub sandbox_must_refuse: PathBuf,
    /// Give every host a surface channel (contract engine-surface-v2 §3; a `remote_layer`
    /// slot's carries size and input only, §17a.1): on Linux a `SOCK_SEQPACKET` pair whose host end is fd 4, on macOS a fresh Mach
    /// service. Its token (and on macOS the service name) go in `init` on the control
    /// channel, never in argv, the environment or a file. The shell's end waits in
    /// [`Supervisor::take_surface`] for the compositor (M1 item 2).
    pub surface_channels: bool,
    /// What bounds a host's process tree (Linux; see [`TreePolicy`]). The default is the
    /// product's; the others are development policies ([`dev_policies`]).
    pub tree: TreePolicy,
    /// Whether a host in a cgroup is kept from leaving it (Linux; see [`Confine`]). The
    /// default is the product's.
    pub confine: Confine,
    /// Linux: the launchers hosts may be started through, tried in this order
    /// ([`crate::launch::candidates`] by default).
    pub launchers: Vec<PathBuf>,
    /// Linux: names in the user's runtime directory (`/run/user/UID`) a host in namespaces
    /// may still reach (an audio socket, say); everything else there is hidden from it.
    pub runtime_keep: Vec<String>,
}

/// Whether this build honours the development tree policies (`TreePolicy::Cgroup` and
/// `Remembered`, every `Confine` but `Namespaces`): a debug build, or the `dev-tree`
/// feature. A release build without it starts every host as the product does, and
/// [`Supervisor::tree_boundary`] says that it ignored the configured policy.
pub const fn dev_policies() -> bool {
    cfg!(debug_assertions) || cfg!(feature = "dev-tree")
}

/// Linux: how a host's process tree is bounded ([`crate::cgroup`], [`crate::process`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TreePolicy {
    /// A cgroup of its own where one can be made, else the busy-only scan (whose gaps are
    /// recorded in [`crate::tree`]). Development only ([`dev_policies`]).
    Cgroup,
    /// A cgroup of its own, or the host does not start (`spawn_failed: tree_untracked: …`):
    /// the product's.
    #[default]
    RequireCgroup,
    /// Never a cgroup: the busy-only scan (tests and measurements; development only).
    Remembered,
}

/// Linux: how a host in a cgroup is kept from leaving it ([`crate::cgroup`], "Moving out").
///
/// - **Namespaces** ([`crate::launch`]): the host starts in user, cgroup and mount
///   namespaces, so the kernel refuses every move out of its cgroup, cgroupfs shows only that
///   cgroup and the user's systemd cannot be asked. `mount(2)` keeps working (bubblewrap). It
///   needs unprivileged user namespaces (Ubuntu 24.04+: the launcher's AppArmor profile).
/// - **Landlock**: writes to cgroupfs are refused; `chmod` is not (the shell sets its
///   cgroup's mode back before each host), and the user's systemd can still be asked. It
///   also refuses `mount(2)` to the whole tree, so bubblewrap (WPE) cannot start under it.
/// - **Off**: a process that moved into the shell's own cgroup and carries the host's tree
///   mark is reported with the end; a move elsewhere is not seen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Confine {
    /// Namespaces, else Landlock, else none; [`Supervisor::tree_boundary`] and the host's
    /// `Ready` say which and why (development and tests).
    Best,
    /// Namespaces, or the host does not start (`spawn_failed: tree_unconfined: …`), also
    /// where there is no cgroup, whatever the tree policy: the product's.
    #[default]
    Namespaces,
    /// Namespaces, else none: an engine that sandboxes with bubblewrap, which Landlock
    /// breaks (development and tests).
    NamespacesOrOff,
    /// Landlock where the kernel has it, else none.
    Landlock,
    /// Landlock, or the host does not start (`spawn_failed: tree_unconfined: …`).
    RequireLandlock,
    /// No confinement.
    Off,
}

/// Linux: how the next host in a cgroup is started, or why it cannot be.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
enum Confinement {
    Namespaces,
    Landlock(i32),
    /// Unconfined, and why.
    None(String),
}

#[cfg(target_os = "linux")]
impl std::fmt::Display for Confinement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Confinement::Namespaces => write!(f, "namespaces (user, cgroup, mount; runtime directory hidden)"),
            Confinement::Landlock(abi) => write!(f, "landlock (ABI {abi})"),
            Confinement::None(why) => write!(f, "unconfined ({why})"),
        }
    }
}

/// Linux: whether `launcher --namespaces --check [-- program]` passed, once per launcher,
/// program and process.
#[cfg(target_os = "linux")]
fn namespaces_here(launcher: &Path, program: Option<&Path>) -> Result<(), String> {
    use std::sync::Mutex;
    type Checked = Vec<((PathBuf, Option<PathBuf>), Result<(), String>)>;
    static CHECKED: Mutex<Checked> = Mutex::new(Vec::new());
    let key = (launcher.to_path_buf(), program.map(Path::to_path_buf));
    let mut checked = CHECKED.lock().expect("launcher checks");
    if let Some((_, result)) = checked.iter().find(|(k, _)| *k == key) {
        return result.clone();
    }
    let result = crate::launch::check(launcher, program);
    checked.push((key, result.clone()));
    result
}

/// Linux: the first of `launchers` that can start `program` (or any host) in namespaces,
/// or why none can (each one's reason).
#[cfg(target_os = "linux")]
fn namespaces_launcher(launchers: &[PathBuf], program: Option<&Path>) -> Result<PathBuf, String> {
    if launchers.is_empty() {
        return Err(format!("no {} (none installed, next to the shell or built with it)", crate::launch::NAME));
    }
    let mut why = Vec::new();
    for launcher in launchers {
        match namespaces_here(launcher, program) {
            Ok(()) => return Ok(launcher.clone()),
            Err(e) => why.push(if launchers.len() > 1 { format!("{}: {e}", launcher.display()) } else { e }),
        }
    }
    Err(why.join("; "))
}

/// Linux: how the next host in a cgroup is confined under `confine`, or the refusal if the
/// policy requires what is not here.
#[cfg(target_os = "linux")]
fn confinement_of(
    confine: Confine,
    landlock_state: &Result<i32, String>,
    namespaces: &Result<PathBuf, String>,
) -> Result<Confinement, String> {
    // Landlock is applied to the spawning thread, so the host must be spawned into its
    // cgroup by glibc: the launcher's own move would be refused.
    let landlock = match (&landlock_state, sys::spawn_into_cgroup_supported()) {
        (Ok(abi), true) => Ok(*abi),
        (Ok(_), false) => Err("Landlock needs glibc's posix_spawnattr_setcgroup_np (2.41)".to_owned()),
        (Err(why), _) => Err(why.clone()),
    };
    let landlock_or_none = || match &landlock {
        Ok(abi) => Confinement::Landlock(*abi),
        Err(why) => Confinement::None(why.clone()),
    };
    Ok(match (confine, namespaces) {
        (Confine::Off, _) => Confinement::None("policy".into()),
        (Confine::Best | Confine::Namespaces | Confine::NamespacesOrOff, Ok(_)) => Confinement::Namespaces,
        (Confine::Namespaces, Err(why)) => return Err(format!("spawn_failed: tree_unconfined: {why}")),
        (Confine::NamespacesOrOff, Err(why)) => Confinement::None(format!("no namespaces: {why}")),
        (Confine::Best, Err(why)) => match landlock_or_none() {
            Confinement::None(no) => Confinement::None(format!("no namespaces: {why}; {no}")),
            other => other,
        },
        (Confine::Landlock, _) => landlock_or_none(),
        (Confine::RequireLandlock, _) => match &landlock {
            Ok(abi) => Confinement::Landlock(*abi),
            Err(why) => return Err(format!("spawn_failed: tree_unconfined: {why}")),
        },
    })
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        SupervisorConfig {
            channel: ChannelConfig::default(),
            hello_deadline: Duration::from_secs(5),
            quiet_notice: Duration::from_millis(2500),
            quiet_kill: Duration::from_secs(6),
            reap_deadline: Duration::from_secs(2),
            stop_grace: Duration::from_secs(2),
            restart: RestartLimits::default(),
            allow_test_hosts: false,
            sandbox_must_refuse: std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default(),
            surface_channels: false,
            tree: TreePolicy::default(),
            confine: Confine::default(),
            #[cfg(target_os = "linux")]
            launchers: crate::launch::candidates(),
            #[cfg(not(target_os = "linux"))]
            launchers: Vec::new(),
            runtime_keep: Vec::new(),
        }
    }
}

/// The shell's policy for one host slot.
#[derive(Clone, Debug)]
pub struct HostSpec {
    pub pin: PathBuf,
    /// The identity's profile directory for this engine (D9).
    pub profile: PathBuf,
    /// Refuse a host the kernel does not call sandboxed (`host_not_sandboxed`).
    pub require_sandbox: bool,
    pub presentation: Presentation,
    /// The host's stderr.
    pub log: Option<PathBuf>,
}

/// One engine and one identity: at most one host at a time.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotKey {
    pub engine: String,
    pub identity: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostId(pub u64);

/// Why no host was started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    UnknownSlot,
    /// The slot's last host failed and is not reaped yet: ask again after
    /// [`SupervisorEvent::Reaped`].
    Reaping,
    /// The last host was not reaped within the deadline.
    ReapTimeout,
    /// Three strikes: only the user's reload starts a host (§15.2).
    RestartLimit,
    Pin(String),
    Profile(String),
    Spawn(String),
    /// A remote-layer slot, and the shell's remote-layer API failed its self-test: no
    /// engine is started (contract §17a, `private_api_missing`).
    PrivateApiMissing,
}

impl Refusal {
    pub fn reason(&self) -> String {
        match self {
            Refusal::UnknownSlot => "unknown_slot".into(),
            Refusal::Reaping => "reaping".into(),
            Refusal::ReapTimeout => "reap_timeout".into(),
            Refusal::RestartLimit => "restart_limit".into(),
            Refusal::PrivateApiMissing => "private_api_missing".into(),
            Refusal::Pin(why) | Refusal::Profile(why) | Refusal::Spawn(why) => why.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageZoom {
    In,
    Out,
    Reset,
}

/// A command from the shell to a host. Loads carry their cause (§15.5) and get an id the
/// host answers with `completed`.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Create {
        target: u64,
        url: String,
        nav: u64,
        cause: Cause,
        visible: bool,
    },
    Navigate {
        target: u64,
        url: String,
        nav: u64,
        cause: Cause,
    },
    Reload {
        target: u64,
        nav: u64,
        cause: Cause,
    },
    Close {
        target: u64,
    },
    /// The engine's own session history: one step back (`back`) or forward. Not answered:
    /// at either end of the history nothing happens. The load it starts is the page's (it
    /// commits as a page-initiated navigation), as a click on a link would.
    History {
        target: u64,
        back: bool,
    },
    /// Only after a user action for this exact document.
    PageZoom { target: u64, gen: u64, op: PageZoom },
    PageEdit {
        target: u64,
        gen: u64,
        select_all: bool,
    },
    /// Remote-layer mode: the cover and the new address are up; the host may show the
    /// document of `gen` (§17a item 2).
    CommitAck {
        target: u64,
        gen: u64,
    },
    /// Remote-layer mode: the shell's cover over `target` went on or off (§17a item 7).
    Cover {
        target: u64,
        on: bool,
    },
    /// Remote-layer mode (§17a.1 item 2): where `target`'s content rectangle is on screen,
    /// top-left in the window system's global logical coordinates (AppKit: origin at the
    /// bottom left of the primary display, y up), and the display it is on. Lossy: only the
    /// newest per target matters.
    Place {
        target: u64,
        x: f64,
        y: f64,
        display: u32,
    },
    Visibility {
        target: u64,
        visible: bool,
    },
    /// The shell's lifecycle decision for a hidden target (contract §21.9): freeze it with
    /// the engine's own mechanism, or let it run again. The host answers with `lifecycle`.
    Freeze {
        target: u64,
        frozen: bool,
    },
    /// The shell's answer to a page-driven request.
    Answer {
        target: u64,
        req: u64,
        allow: bool,
    },
    Quit,
    /// Test hosts only.
    Test(Value),
}

pub fn cause_name(cause: Cause) -> &'static str {
    match cause {
        Cause::User => "user",
        Cause::Agent => "agent",
        Cause::Restore => "restore",
    }
}

impl Command {
    fn encode(&self, id: Option<u64>) -> Value {
        let mut value = match self {
            Command::Create { target, url, nav, cause, visible } => {
                json!({"cmd": "create", "target": target, "url": url, "nav": nav, "cause": cause_name(*cause), "visible": visible})
            }
            Command::Navigate { target, url, nav, cause } => {
                json!({"cmd": "navigate", "target": target, "url": url, "nav": nav, "cause": cause_name(*cause)})
            }
            Command::Reload { target, nav, cause } => {
                json!({"cmd": "reload", "target": target, "nav": nav, "cause": cause_name(*cause)})
            }
            Command::Close { target } => json!({"cmd": "close", "target": target}),
            Command::PageZoom { target, gen, op } => {
                let op = match op { PageZoom::In => "in", PageZoom::Out => "out", PageZoom::Reset => "reset" };
                json!({"cmd":"page_zoom","target":target,"gen":gen,"op":op})
            }
            Command::PageEdit { target, gen, select_all } => {
                json!({"cmd":"page_edit","target":target,"gen":gen,"op":if *select_all { "select_all" } else { "copy" }})
            }
            Command::History { target, back } => {
                json!({"cmd": "history", "target": target, "op": if *back { "back" } else { "forward" }})
            }
            Command::CommitAck { target, gen } => json!({"cmd": "commit_ack", "target": target, "gen": gen}),
            Command::Cover { target, on } => json!({"cmd": "cover", "target": target, "on": on}),
            Command::Place { target, x, y, display } => {
                json!({"cmd": "place", "target": target, "x": x, "y": y, "display": display})
            }
            Command::Visibility { target, visible } => {
                json!({"cmd": "visibility", "target": target, "visible": visible})
            }
            Command::Answer { target, req, allow } => {
                json!({"cmd": "answer", "target": target, "req": req, "allow": allow})
            }
            Command::Freeze { target, frozen } => json!({"cmd": "freeze", "target": target, "frozen": frozen}),
            Command::Quit => json!({"cmd": "quit"}),
            Command::Test(value) => json!({"cmd": "test", "do": value}),
        };
        if let (Some(id), Some(object)) = (id, value.as_object_mut()) {
            object.insert("id".into(), json!(id));
        }
        value
    }

    fn answered(&self) -> bool {
        matches!(self, Command::Create { .. } | Command::Navigate { .. } | Command::Reload { .. })
    }

    /// Latest-state commands: a later one replaces a waiting one at the outbox's tail.
    fn lossy(&self) -> Lossy {
        match self {
            Command::Cover { target, .. } => Some(("cover", *target)),
            Command::Place { target, .. } => Some(("place", *target)),
            Command::Visibility { target, .. } => Some(("visibility", *target)),
            Command::Freeze { target, .. } => Some(("freeze", *target)),
            _ => None,
        }
    }
}

/// What the kernel said about a ready host's sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxReport {
    pub required: bool,
    pub verdict: Result<String, &'static str>,
    /// What the hello claimed (never used).
    pub host_said: Option<bool>,
    /// How often the kernel was asked: 2 when the first answer was `threads_changing`.
    pub asked: u32,
}

/// The verdict at hello, asked once more when the host's thread list did not hold still
/// (`threads_changing`): a host may be starting its thread pools at its hello. A second
/// `threads_changing` stands, and counts against the host like any other refusal.
fn verdict_at_hello<E>(mut ask: impl FnMut() -> Result<E, &'static str>) -> (Result<E, &'static str>, u32) {
    match ask() {
        Err("threads_changing") => (ask(), 2),
        first => (first, 1),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SupervisorEvent {
    Ready {
        host: HostId,
        slot: SlotKey,
        hello: Hello,
        sandbox: SandboxReport,
        spawn_to_hello: Duration,
        pin_check: Duration,
        /// What bounds this host's process tree ([`Supervisor::host_tree`]).
        tree: String,
    },
    Event {
        host: HostId,
        slot: SlotKey,
        event: Event,
    },
    Responding {
        host: HostId,
        slot: SlotKey,
        responding: bool,
    },
    /// The channel refused a page's request over its tab's request share (contract §21.8)
    /// and answered it `allow:false`; the shell tells the front end.
    Refused {
        host: HostId,
        slot: SlotKey,
        target: u64,
        kind: RequestKind,
        req: u64,
    },
    /// The host failed and was killed. `target`: the one open target the failure names.
    Failed {
        host: HostId,
        slot: SlotKey,
        reason: String,
        kind: FailureKind,
        target: Option<u64>,
    },
    /// A failed host was reaped; the slot's decision (§15.2).
    Reaped {
        host: HostId,
        slot: SlotKey,
        decision: Decision,
        after: Option<Duration>,
        /// What of the host's tree could not be ended (processes still alive, a cgroup
        /// that would not empty, a failed kill). `None`: zero processes are left.
        left: Option<String>,
    },
    /// A failed host was not reaped in time: the slot waits for the user.
    ReapTimeout {
        host: HostId,
        slot: SlotKey,
    },
    /// A host stopped on request was reaped.
    Stopped {
        host: HostId,
        slot: SlotKey,
        /// As for [`SupervisorEvent::Reaped`].
        left: Option<String>,
    },
}

/// Classifies a failure reason (§15.1).
pub fn failure_kind(reason: &str) -> FailureKind {
    match reason {
        "host_died" | "host_unresponsive" | "connect_timeout" | "host_not_draining" | "fence_timeout" | "flood"
        | "frame_rate" => FailureKind::PageCausable,
        _ => FailureKind::HostFault,
    }
}

/// A latest-state command's kind and target (see [`Command::lossy`]).
type Lossy = Option<(&'static str, u64)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Connecting,
    Ready,
    Stopping,
    Failed,
}

struct Host {
    slot: SlotKey,
    process: HostProcess,
    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
    _peers: Option<crate::gecko_lab::Group>,
    channel: Channel,
    mark: Mark,
    phase: Phase,
    spawned_at: Instant,
    pin_check: Duration,
    engine: String,
    build_id: String,
    /// The pin's variant: the host's hello must say the same (`test_hooks` for a test pin).
    variant: Variant,
    presentation: Presentation,
    require_sandbox: bool,
    pre_ready: Vec<(Vec<u8>, Lossy)>,
    outstanding: BTreeSet<u64>,
    responding: bool,
    failure: Option<(FailureKind, Instant)>,
    stop_deadline: Option<Instant>,
    /// A stopping host's tree was killed (its own exit seen, or the grace ran out).
    stop_killed: bool,
    failed_recorded: bool,
    reap_timeout_reported: bool,
    /// What bounds its process tree, for `Ready` and [`Supervisor::host_tree`].
    tree: String,
}

struct Slot {
    spec: HostSpec,
    restart: HostSlot,
    host: Option<HostId>,
    reaping: Option<HostId>,
    reap_timed_out: bool,
}

/// A slot's state, for the shell and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotView {
    pub strikes: u32,
    pub host: Option<HostId>,
    pub reaping: bool,
    pub reap_timed_out: bool,
}

/// The shell's end of a host's surface channel (engine-surface-v2 §3), for the compositor.
/// The receiver checks the CONNECT against `pid` and `token`, and binds the channel to
/// `identity` (one host serves one identity, §16).
#[derive(Debug)]
pub struct SurfaceEnd {
    pub host: HostId,
    pub slot: SlotKey,
    pub pid: u32,
    pub token: [u8; 32],
    /// When the host was spawned: CONNECT is due within the receiver's connect deadline.
    pub spawned_at: Instant,
    /// The slot's presentation: a remote-layer host's channel carries no buffers or frames
    /// and its CONNECT must say so (§17a.1).
    pub presentation: Presentation,
    /// The shell's end of the socket pair (the host has the other end at fd 4).
    #[cfg(target_os = "linux")]
    pub socket: std::os::fd::OwnedFd,
    /// The checked-in service's receive right (owned by whoever takes this end).
    #[cfg(target_os = "macos")]
    pub service: u32,
}

/// A surface channel made before the spawn: the shell's end, the host's end, and the
/// `surface` object for `init`.
struct SurfacePlan {
    token: [u8; 32],
    init: Value,
    #[cfg(target_os = "linux")]
    shell: std::os::fd::OwnedFd,
    #[cfg(target_os = "linux")]
    host: std::os::fd::OwnedFd,
    #[cfg(target_os = "macos")]
    service: u32,
}

fn surface_plan() -> Result<SurfacePlan, String> {
    let mut token = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut token))
        .map_err(|e| format!("spawn_failed: no randomness: {e}"))?;
    #[cfg(target_os = "linux")]
    {
        let (shell, host) =
            native_surface::fd::socketpair().map_err(|e| format!("spawn_failed: surface socketpair: {e}"))?;
        Ok(SurfacePlan { token, init: json!({"token": pin::hex(&token), "fd": 4}), shell, host })
    }
    #[cfg(target_os = "macos")]
    {
        let mut name = [0u8; 16];
        fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut name))
            .map_err(|e| format!("spawn_failed: no randomness: {e}"))?;
        let name = format!("dev.axiosozo.surface2.{}", pin::hex(&name));
        let service =
            native_surface::mach::check_in(&name).map_err(|e| format!("spawn_failed: surface check_in: {e}"))?;
        native_surface::mach::set_qlimit(service, native_surface::mach_shell::QUEUE_LIMIT);
        Ok(SurfacePlan { token, init: json!({"token": pin::hex(&token), "service": name}), service })
    }
}

pub struct Supervisor {
    config: SupervisorConfig,
    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
    graphics: crate::gecko_lab::Graphics,
    surfaces: Vec<SurfaceEnd>,
    slots: BTreeMap<SlotKey, Slot>,
    hosts: BTreeMap<HostId, Host>,
    next_host: u64,
    next_command: u64,
    epoch: Instant,
    wake: Arc<Wake>,
    seen: u64,
    /// Linux: where host cgroups are made, or why none can be.
    #[cfg(target_os = "linux")]
    cgroups: Result<crate::cgroup::Cgroups, String>,
    /// Linux: the Landlock ABI, or why there is none.
    #[cfg(target_os = "linux")]
    landlock: Result<i32, String>,
    /// Linux: the launcher that can start hosts in namespaces here (its check, without a
    /// program), or why none can.
    #[cfg(target_os = "linux")]
    namespaces: Result<PathBuf, String>,
    /// What [`Supervisor::new`] changed of the configured policy (a release build).
    policy_note: Option<String>,
}

const MAX_OUTSTANDING: usize = 4096;

fn token() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("spawn_failed: no randomness: {e}"))?;
    Ok(pin::hex(&bytes))
}

/// The host's environment, built and never inherited: nothing in it names code to load.
fn environment(extra: &BTreeMap<String, String>) -> Vec<String> {
    let mut env: Vec<String> = ["HOME", "USER", "LOGNAME", "TMPDIR"]
        .iter()
        .filter_map(|name| {
            std::env::var(name).ok().filter(|v| !v.contains('\0')).map(|value| format!("{name}={value}"))
        })
        .collect();
    env.push("PATH=/usr/bin:/bin".into());
    env.extend(extra.iter().map(|(name, value)| format!("{name}={value}")));
    env
}

impl Supervisor {
    pub fn new(mut config: SupervisorConfig) -> Supervisor {
        let product = (TreePolicy::RequireCgroup, Confine::Namespaces);
        let policy_note = (!dev_policies() && (config.tree, config.confine) != product).then(|| {
            let note = format!(
                "the development policy (tree {:?}, confine {:?}) is ignored in a release build without the dev-tree feature",
                config.tree, config.confine
            );
            (config.tree, config.confine) = product;
            note
        });
        #[cfg(target_os = "linux")]
        let cgroups = match config.tree {
            TreePolicy::Remembered => Err("policy".to_owned()),
            _ => crate::cgroup::Cgroups::detect(!config.launchers.is_empty()),
        };
        #[cfg(target_os = "linux")]
        let namespaces = match (&cgroups, config.confine) {
            (Ok(_), Confine::Best | Confine::Namespaces | Confine::NamespacesOrOff) => {
                namespaces_launcher(&config.launchers, None)
            }
            _ => Err("not asked for".to_owned()),
        };
        Supervisor {
            config,
            surfaces: Vec::new(),
            slots: BTreeMap::new(),
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
            graphics: crate::gecko_lab::Graphics::default(),
            hosts: BTreeMap::new(),
            next_host: 0,
            next_command: 0,
            epoch: Instant::now(),
            wake: Arc::new(Wake::default()),
            seen: 0,
            #[cfg(target_os = "linux")]
            cgroups,
            #[cfg(target_os = "linux")]
            landlock: crate::cgroup::landlock(),
            #[cfg(target_os = "linux")]
            namespaces,
            policy_note,
        }
    }

    /// What bounds the hosts' process trees here, as the next host would get it:
    /// `cgroup <dir>, <confinement>` (Linux, the shell's cgroup under which each host gets
    /// its own; confinement `landlock (ABI n)`, `unconfined (policy)` or `unconfined
    /// (<why>)`), or `remembered (<why>)`. A host that did not get this says so in its
    /// `Ready` ([`Supervisor::host_tree`]).
    pub fn tree_boundary(&self) -> String {
        #[cfg(target_os = "linux")]
        let words = match (&self.cgroups, self.config.tree) {
            (Err(why), _) if self.config.confine == Confine::Namespaces => {
                format!("none: spawn_failed: tree_unconfined: no cgroup for the namespaces: {why}")
            }
            (_, TreePolicy::Remembered) => format!("remembered (policy){}", self.fallback_words()),
            (Ok(cgroups), _) => match self.confinement(&self.namespaces) {
                Ok(how) => format!("cgroup {}, {how}", cgroups.base().display()),
                Err(refusal) => format!("none: {refusal}"),
            },
            (Err(why), TreePolicy::RequireCgroup) => format!("none: spawn_failed: tree_untracked: {why}"),
            (Err(why), _) => format!("remembered ({why}){}", self.fallback_words()),
        };
        #[cfg(not(target_os = "linux"))]
        let words = "remembered (kqueue NOTE_FORK and pid versions)".to_owned();
        match &self.policy_note {
            Some(note) => format!("{words}; {note}"),
            None => words,
        }
    }

    /// Linux: how the next host in a cgroup is confined, or the refusal if the policy
    /// requires what is not here.
    #[cfg(target_os = "linux")]
    fn confinement(&self, namespaces: &Result<PathBuf, String>) -> Result<Confinement, String> {
        confinement_of(self.config.confine, &self.landlock, namespaces)
    }

    /// Linux, without a cgroup: what keeps the tree together (development and tests only).
    #[cfg(target_os = "linux")]
    fn fallback_words(&self) -> &'static str {
        if self.plain_launcher().is_some() {
            ", subreaper host and shell (development only)"
        } else {
            ", no launcher: no subreaper (development only)"
        }
    }

    /// Linux: a launcher for a host without namespaces (a subreaper, or the cgroup join): not
    /// an installed one, which starts hosts in namespaces only.
    #[cfg(target_os = "linux")]
    fn plain_launcher(&self) -> Option<&PathBuf> {
        self.config.launchers.iter().find(|l| !crate::launch::installed(l))
    }

    /// Linux: what [`crate::cgroup::Cgroups::detect`] swept of shells that were killed.
    #[cfg(target_os = "linux")]
    pub fn swept(&self) -> &[String] {
        self.cgroups.as_ref().map(|c| c.swept()).unwrap_or(&[])
    }

    /// What bounds `host`'s process tree.
    pub fn host_tree(&self, host: HostId) -> Option<String> {
        self.hosts.get(&host).map(|h| h.tree.clone())
    }

    pub fn config(&self) -> &SupervisorConfig {
        &self.config
    }

    fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    /// Sets (or replaces) the policy of a slot. Strikes are kept.
    pub fn configure_slot(&mut self, key: SlotKey, spec: HostSpec) {
        let limits = self.config.restart;
        self.slots.entry(key).and_modify(|slot| slot.spec = spec.clone()).or_insert_with(|| Slot {
            spec,
            restart: HostSlot::new(limits),
            host: None,
            reaping: None,
            reap_timed_out: false,
        });
    }

    pub fn slot(&self, key: &SlotKey) -> Option<SlotView> {
        self.slots.get(key).map(|slot| SlotView {
            strikes: slot.restart.strikes(),
            host: slot.host,
            reaping: slot.reaping.is_some(),
            reap_timed_out: slot.reap_timed_out,
        })
    }

    /// The user reloaded a tab of `key` in its running host: every strike goes (§15.2).
    pub fn user_reloaded(&mut self, key: &SlotKey) {
        if let Some(slot) = self.slots.get_mut(key) {
            slot.restart.user_reloaded();
        }
    }

    /// A host for `key`: the running one (no cost), or a new one started for `by`
    /// (§15.2: the user's start clears every strike; an agent's after a failure costs one;
    /// an automatic one costs one).
    pub fn ensure_host(&mut self, key: &SlotKey, by: Start) -> Result<HostId, Refusal> {
        let allow_test = self.config.allow_test_hosts;
        #[cfg(target_os = "linux")]
        let fallback_words = self.fallback_words();
        #[cfg(target_os = "linux")]
        let plain = self.plain_launcher().cloned();
        #[cfg(target_os = "linux")]
        let confine = self.config.confine;
        // The shells' lock directory, where the launcher's cover of the runtime directory
        // does not already hide it.
        #[cfg(target_os = "linux")]
        let hide: Vec<PathBuf> = self
            .cgroups
            .as_ref()
            .ok()
            .and_then(|c| c.lock_dir())
            .filter(|d| crate::cgroup::runtime_dir().is_none_or(|run| !d.starts_with(run)))
            .map(Path::to_path_buf)
            .into_iter()
            .collect();
        #[cfg(not(target_os = "linux"))]
        let tree = self.tree_boundary();
        let slot = self.slots.get_mut(key).ok_or(Refusal::UnknownSlot)?;
        if by == Start::User {
            slot.restart.user_reloaded();
        }
        if let Some(host) = slot.host {
            return Ok(host);
        }
        if slot.reaping.is_some() {
            return Err(if slot.reap_timed_out { Refusal::ReapTimeout } else { Refusal::Reaping });
        }
        if !slot.restart.may_start(by) {
            return Err(Refusal::RestartLimit);
        }
        let load = || fs::read(&slot.spec.pin).map_err(|e| Refusal::Pin(format!("pin_unreadable: {e}")));
        #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
        let text = if key.engine == "gecko" {
            let raw = crate::gecko_preview::resolve(&slot.spec).map_err(Refusal::Pin)?;
            if self.config.surface_channels && !allow_test {
                self.graphics.schedule();
            }
            raw
        } else {
            load()?
        };
        #[cfg(not(all(target_os = "macos", feature = "preview-gecko")))]
        let text = load()?;
        #[cfg(all(target_os = "macos", not(feature = "preview-gecko"), debug_assertions, feature = "offline-gecko-peers"))]
        if key.engine == "gecko" && self.config.surface_channels && !allow_test {
            self.graphics.begin(&text);
        }
        let verified = Pin::parse(&text).and_then(|pin| pin.verify()).map_err(Refusal::Pin)?;
        if verified.engine != key.engine {
            return Err(Refusal::Pin("pin_mismatch: the pin is for another engine".into()));
        }
        if verified.variant == Variant::Test && !allow_test {
            return Err(Refusal::Pin("pin_mismatch: the pinned application is a test build".into()));
        }
        crate::profile::prepare(&slot.spec.profile, &verified.profile).map_err(Refusal::Profile)?;

        let token = token().map_err(Refusal::Spawn)?;
        let (shell_end, host_end) =
            UnixStream::pair().map_err(|e| Refusal::Spawn(format!("spawn_failed: socketpair: {e}")))?;
        let null = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")
            .map_err(|e| Refusal::Spawn(format!("spawn_failed: /dev/null: {e}")))?;
        let log = match &slot.spec.log {
            Some(path) => Some(
                fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(path)
                    .map_err(|e| Refusal::Spawn(format!("spawn_failed: log: {e}")))?,
            ),
            None => None,
        };
        let cstring =
            |text: String| std::ffi::CString::new(text).map_err(|_| Refusal::Spawn("spawn_failed: NUL".into()));
        // Linux: a cgroup of its own, or (development and tests only) the fallback. Once the
        // shell has cgroups, a host whose cgroup cannot be made is refused, never moved to
        // the fallback.
        #[cfg(target_os = "linux")]
        let cgroup = match (&self.cgroups, self.config.tree) {
            (_, TreePolicy::Remembered) if confine == Confine::Namespaces => {
                return Err(Refusal::Spawn(
                    "spawn_failed: tree_unconfined: no cgroup for the namespaces (tree policy)".into(),
                ))
            }
            (_, TreePolicy::Remembered) => Err("remembered (policy)".to_owned()),
            (Ok(cgroups), _) => match cgroups.create() {
                Ok(cgroup) => Ok(cgroup),
                Err(e) => return Err(Refusal::Spawn(format!("spawn_failed: tree_untracked: cgroup: {e}"))),
            },
            (Err(why), TreePolicy::RequireCgroup) => {
                return Err(Refusal::Spawn(format!("spawn_failed: tree_untracked: {why}")))
            }
            // Namespaces need a cgroup, whatever the tree policy: never the fallback.
            (Err(why), _) if confine == Confine::Namespaces => {
                return Err(Refusal::Spawn(format!(
                    "spawn_failed: tree_unconfined: no cgroup for the namespaces: {why}"
                )))
            }
            (Err(why), _) => Err(format!("remembered ({why})")),
        };
        // The launcher that can start this host in namespaces (an installed one lists it).
        #[cfg(target_os = "linux")]
        let namespaces = match &self.namespaces {
            Ok(_) => namespaces_launcher(&self.config.launchers, Some(&verified.executable)),
            Err(why) => Err(why.clone()),
        };
        #[cfg(target_os = "linux")]
        let confinement = match (&cgroup, confinement_of(confine, &self.landlock, &namespaces)) {
            (Err(_), _) => None,
            (Ok(_), Ok(how)) => Some(how),
            (Ok(cgroup), Err(refusal)) => {
                let _ = cgroup.remove();
                return Err(Refusal::Spawn(refusal));
            }
        };
        #[cfg(target_os = "linux")]
        let tree = match (&cgroup, &confinement) {
            (Ok(cgroup), Some(how)) => format!(
                "cgroup {}, {how}{}",
                cgroup.dir().display(),
                cgroup.repaired().map(|r| format!("; repaired: {r}")).unwrap_or_default()
            ),
            (Err(why), _) => format!("{why}{fallback_words}"),
            (Ok(cgroup), None) => format!("cgroup {}", cgroup.dir().display()),
        };
        // A mark in the environment of everything the host starts: the fallback's end
        // searches for it ([`crate::tree::marked`]), and with a cgroup it names what moved
        // into the shell's own cgroup from this host's tree.
        #[cfg(target_os = "linux")]
        let tree_mark = Some(format!("AXIO_HOST_TREE={}", crate::supervisor::token().map_err(Refusal::Spawn)?));
        #[cfg(target_os = "linux")]
        let environment: Vec<String> =
            environment(&verified.environment).into_iter().chain(tree_mark.clone()).collect();
        #[cfg(not(target_os = "linux"))]
        let environment = environment(&verified.environment);
        // Linux: through the launcher, which execs the host (same pid): in namespaces with a
        // cgroup, as a subreaper without one.
        // Where glibc cannot spawn into a cgroup, the launcher moves itself there first.
        #[cfg(target_os = "linux")]
        let join = cgroup.as_ref().ok().filter(|_| !sys::spawn_into_cgroup_supported()).map(|c| c.dir().to_path_buf());
        #[cfg(target_os = "linux")]
        let behind = match (&cgroup, &confinement, &namespaces) {
            (Ok(_), Some(Confinement::Namespaces), Ok(launcher)) => Some((
                launcher.clone(),
                crate::launch::Behind {
                    join: join.clone(),
                    namespaces: true,
                    hide,
                    keep: self.config.runtime_keep.clone(),
                    ..Default::default()
                },
            )),
            (Ok(cgroup), _, _) if join.is_some() => match &plain {
                Some(launcher) => {
                    Some((launcher.clone(), crate::launch::Behind { join: join.clone(), ..Default::default() }))
                }
                None => {
                    let _ = cgroup.remove();
                    return Err(Refusal::Spawn(
                        "spawn_failed: tree_untracked: no launcher to move the host into its cgroup".into(),
                    ));
                }
            },
            (Err(_), _, _) => plain.map(|l| (l, crate::launch::Behind { subreaper: true, ..Default::default() })),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        if cgroup.is_err() && behind.is_some() {
            // What a dead host leaves comes to the shell, not to init.
            crate::cgroup::shell_subreaper();
        }
        #[cfg(target_os = "linux")]
        let (program, argv) = match &behind {
            Some((launcher, how)) => (
                cstring(launcher.to_string_lossy().into_owned())?,
                crate::launch::arguments(launcher, how, &verified.executable, &verified.argv(&slot.spec.profile))
                    .into_iter()
                    .map(cstring)
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            None => (
                cstring(verified.executable.to_string_lossy().into_owned())?,
                verified.argv(&slot.spec.profile).into_iter().map(cstring).collect::<Result<Vec<_>, _>>()?,
            ),
        };
        #[cfg(not(target_os = "linux"))]
        let program = cstring(verified.executable.to_string_lossy().into_owned())?;
        #[cfg(not(target_os = "linux"))]
        let argv = verified.argv(&slot.spec.profile).into_iter().map(cstring).collect::<Result<Vec<_>, _>>()?;
        let envp = environment.into_iter().map(cstring).collect::<Result<Vec<_>, _>>()?;
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
        let peers = crate::gecko_lab::Plan::prepare(
            &text, &verified, &slot.spec, &self.config.sandbox_must_refuse, log.as_ref(),
        ).map_err(|why| Refusal::Pin(format!("gecko_peer_plan: {why}")))?;
        let surface = if self.config.surface_channels { Some(surface_plan().map_err(Refusal::Spawn)?) } else { None };
        #[cfg(target_os = "linux")]
        let channels: Vec<_> =
            std::iter::once(host_end.as_fd()).chain(surface.as_ref().map(|plan| plan.host.as_fd())).collect();
        #[cfg(not(target_os = "linux"))]
        let channels = [host_end.as_fd()];
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
        let channels: Vec<_> = channels.into_iter().chain(peers.as_ref().map(|plan| plan.host_end.as_fd())).collect();
        let request = sys::SpawnRequest {
            program: &program,
            argv: &argv,
            envp: &envp,
            null: null.as_fd(),
            stderr: log.as_ref().map(|f| f.as_fd()),
            channels: &channels,
            #[cfg(target_os = "linux")]
            cgroup: cgroup.as_ref().ok().filter(|_| join.is_none()).map(|c| c.handle()),
        };
        #[cfg(target_os = "linux")]
        let spawned = if matches!(confinement, Some(Confinement::Landlock(_))) {
            crate::cgroup::spawn_confined(&request)
        } else {
            sys::spawn(&request)
        };
        #[cfg(not(target_os = "linux"))]
        let spawned = sys::spawn(&request);
        #[cfg(target_os = "linux")]
        if spawned.is_err() {
            if let Ok(cgroup) = &cgroup {
                let _ = cgroup.remove();
            }
        }
        #[cfg(target_os = "macos")]
        if spawned.is_err() {
            if let Some(plan) = &surface {
                native_surface::mach::destroy_receive_right(plan.service);
            }
        }
        let pid = spawned.map_err(|e| Refusal::Spawn(format!("spawn_failed: {e}")))?;
        drop(host_end);
        let mark = Mark::of(pid);
        let wake = self.wake.clone();
        #[cfg(target_os = "linux")]
        let boundary = match cgroup {
            // In namespaces nothing can move out: no stray to look for.
            Ok(cgroup) => {
                Boundary::Cgroup { cgroup, mark: tree_mark.filter(|_| confinement != Some(Confinement::Namespaces)) }
            }
            Err(_) => Boundary::Remembered { mark: tree_mark },
        };
        #[cfg(not(target_os = "linux"))]
        let boundary = Boundary::Remembered { mark: None };
        let process = HostProcess::watch(pid, boundary, move || wake.notify());
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
        let peers = match peers.map(|p| p.attach(&process)).transpose() {
            Ok(peers) => peers,
            Err(reason) => {
                process.kill();
                if let Some(plan) = &surface {
                    native_surface::mach::destroy_receive_right(plan.service);
                }
                return Err(Refusal::Spawn(format!("gecko_peer_owner: {reason}")));
            }
        };
        // A starting host starts its helpers.
        process.busy();
        let channel = match Channel::start(
            shell_end,
            self.config.channel.clone(),
            token.clone(),
            pid as u32,
            allow_test,
            self.wake.clone(),
        ) {
            Ok(channel) => channel,
            Err(e) => {
                process.kill();
                #[cfg(target_os = "macos")]
                if let Some(plan) = &surface {
                    native_surface::mach::destroy_receive_right(plan.service);
                }
                return Err(Refusal::Spawn(format!("spawn_failed: channel: {e}")));
            }
        };
        let mut init = json!({"cmd": "init", "token": token, "identity": key.identity, "protocol": PROTOCOL});
        if let Some(plan) = &surface {
            init["surface"] = plan.init.clone();
        }
        channel.send(serde_json::to_vec(&init).expect("json"), None);

        let now_ns = self.epoch.elapsed().as_nanos() as u64;
        slot.restart.started(now_ns, by);
        self.next_host += 1;
        let id = HostId(self.next_host);
        if let Some(plan) = surface {
            #[cfg(target_os = "linux")]
            drop(plan.host);
            self.surfaces.push(SurfaceEnd {
                host: id,
                slot: key.clone(),
                pid: pid as u32,
                token: plan.token,
                spawned_at: Instant::now(),
                presentation: slot.spec.presentation,
                #[cfg(target_os = "linux")]
                socket: plan.shell,
                #[cfg(target_os = "macos")]
                service: plan.service,
            });
        }
        slot.host = Some(id);
        slot.reap_timed_out = false;
        let host = Host {
            slot: key.clone(),
            process,
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
            _peers: peers,
            channel,
            mark,
            phase: Phase::Connecting,
            spawned_at: Instant::now(),
            pin_check: verified.took,
            engine: verified.engine.clone(),
            build_id: verified.build_id.clone(),
            variant: verified.variant,
            presentation: slot.spec.presentation,
            require_sandbox: slot.spec.require_sandbox,
            pre_ready: Vec::new(),
            outstanding: BTreeSet::new(),
            responding: true,
            failure: None,
            stop_deadline: None,
            stop_killed: false,
            failed_recorded: false,
            reap_timeout_reported: false,
            tree,
        };
        self.hosts.insert(id, host);
        Ok(id)
    }

    /// The shell's end of `host`'s surface channel, once (see
    /// [`SupervisorConfig::surface_channels`]).
    pub fn take_surface(&mut self, host: HostId) -> Option<SurfaceEnd> {
        let at = self.surfaces.iter().position(|end| end.host == host)?;
        Some(self.surfaces.remove(at))
    }

    pub fn host_pid(&self, host: HostId) -> Option<i32> {
        self.hosts.get(&host).map(|h| h.process.pid())
    }

    /// Scans of `host`'s tree so far (Linux without a cgroup; zero otherwise on Linux).
    pub fn host_tree_scans(&self, host: HostId) -> Option<u64> {
        self.hosts.get(&host).map(|h| h.process.scans())
    }

    /// `host`'s cgroup (Linux), if it has one.
    pub fn host_cgroup(&self, host: HostId) -> Option<PathBuf> {
        match self.hosts.get(&host)?.process.boundary() {
            #[cfg(target_os = "linux")]
            Boundary::Cgroup { cgroup, .. } => Some(cgroup.dir().to_path_buf()),
            Boundary::Remembered { .. } => None,
        }
    }

    pub fn is_ready(&self, host: HostId) -> bool {
        self.hosts.get(&host).is_some_and(|h| h.phase == Phase::Ready)
    }

    pub fn counters(&self, host: HostId) -> Option<Counters> {
        self.hosts.get(&host).map(|h| h.channel.counters())
    }

    /// Queue entries (placeholders too) and the bytes they count, waiting for the shell's
    /// thread on `host`'s channel.
    pub fn waiting(&self, host: HostId) -> Option<(usize, usize)> {
        self.hosts.get(&host).map(|h| h.channel.waiting())
    }

    /// Hosts the supervisor still holds (running, failing, or not yet reaped).
    pub fn hosts(&self) -> Vec<HostId> {
        self.hosts.keys().copied().collect()
    }

    /// The shell opened `target` in `host` (call before sending its `create`).
    pub fn target_opened(&mut self, host: HostId, target: u64) {
        if let Some(h) = self.hosts.get(&host) {
            h.channel.target_opened(target);
        }
    }

    pub fn target_closed(&mut self, host: HostId, target: u64) {
        if let Some(h) = self.hosts.get(&host) {
            h.channel.target_closed(target);
        }
    }

    /// Queues a command. Before the host is ready it waits (an unchecked host never gets an
    /// address); to a failed host it goes nowhere. Returns the command's id if the host
    /// answers it.
    pub fn send(&mut self, host: HostId, command: Command) -> Option<u64> {
        let allow_test = self.config.allow_test_hosts;
        let h = self.hosts.get_mut(&host)?;
        if matches!(h.phase, Phase::Failed | Phase::Stopping) || (matches!(command, Command::Test(_)) && !allow_test) {
            return None;
        }
        h.process.busy();
        let id = if command.answered() {
            self.next_command += 1;
            if h.outstanding.len() >= MAX_OUTSTANDING {
                let oldest = *h.outstanding.iter().next().expect("not empty");
                h.outstanding.remove(&oldest);
            }
            h.outstanding.insert(self.next_command);
            Some(self.next_command)
        } else {
            None
        };
        let line = serde_json::to_vec(&command.encode(id)).expect("json");
        if h.phase == Phase::Ready {
            h.channel.send(line, command.lossy());
        } else {
            h.pre_ready.push((line, command.lossy()));
        }
        id
    }

    /// Test supervisors only ([`SupervisorConfig::allow_test_hosts`]): queues `line` as it
    /// is (a newline is added) to a ready host, for tests of a host's refusal of lines an
    /// honest shell never sends. Returns whether it was queued.
    pub fn send_raw_for_test(&mut self, host: HostId, line: Vec<u8>) -> bool {
        if !self.config.allow_test_hosts {
            return false;
        }
        match self.hosts.get(&host) {
            Some(h) if h.phase == Phase::Ready => {
                h.channel.send(line, None);
                true
            }
            _ => false,
        }
    }

    /// The shell found a host fault (a protocol violation the channel cannot see, such as a
    /// generation that went back). `target`: the open target the message named, if any.
    pub fn fail_host(&mut self, host: HostId, reason: &str, target: Option<u64>) -> Vec<SupervisorEvent> {
        let mut out = Vec::new();
        if let Some(h) = self.hosts.get(&host) {
            h.channel.fail(reason, target);
        }
        self.fail(host, &mut out);
        out
    }

    /// Asks a host to quit (its last tab closed): no strike; a healthy run still removes one.
    pub fn stop_host(&mut self, host: HostId) {
        let grace = self.config.stop_grace;
        let Some(h) = self.hosts.get_mut(&host) else { return };
        if matches!(h.phase, Phase::Failed | Phase::Stopping) {
            return;
        }
        if h.phase == Phase::Ready {
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
            if let Some(group) = &h._peers {
                group.timing.request();
            }
            h.channel.send(serde_json::to_vec(&Command::Quit.encode(None)).expect("json"), None);
        } else {
            h.process.kill();
        }
        h.phase = Phase::Stopping;
        h.stop_deadline = Some(Instant::now() + grace);
        if let Some(slot) = self.slots.get_mut(&h.slot) {
            slot.host = None;
            slot.reaping = Some(host);
        }
    }

    /// The notifier hosts' news rings (control lines, a host exiting): a UI can sleep on it
    /// on another thread and refresh only when it fires, instead of polling.
    pub fn waker(&self) -> Arc<Wake> {
        self.wake.clone()
    }

    /// Blocks until any host has news or `timeout` passes (headless drivers and tests; a
    /// UI calls [`Supervisor::poll`] on its refresh instead).
    pub fn wait(&mut self, timeout: Duration) {
        self.seen = self.wake.wait(self.seen, timeout);
    }

    fn fail(&mut self, host: HostId, out: &mut Vec<SupervisorEvent>) {
        let Some(h) = self.hosts.get_mut(&host) else { return };
        if matches!(h.phase, Phase::Failed | Phase::Stopping) {
            return;
        }
        let failure =
            h.channel.failure().unwrap_or(crate::channel::Failure { reason: "host_died".into(), target: None });
        h.channel.fail(failure.reason.clone(), failure.target);
        h.process.kill();
        h.phase = Phase::Failed;
        let kind = failure_kind(&failure.reason);
        h.failure = Some((kind, Instant::now()));
        h.pre_ready.clear();
        if let Some(slot) = self.slots.get_mut(&h.slot) {
            slot.host = None;
            slot.reaping = Some(host);
        }
        out.push(SupervisorEvent::Failed {
            host,
            slot: h.slot.clone(),
            reason: failure.reason,
            kind,
            target: failure.target,
        });
    }

    /// Checks a host's hello against the pin and the slot's policy, and asks the kernel
    /// about its sandbox.
    fn ready(&mut self, host: HostId, hello: Hello, out: &mut Vec<SupervisorEvent>) {
        let must_refuse = self.config.sandbox_must_refuse.clone();
        let h = self.hosts.get_mut(&host).expect("host");
        let fault = if hello.engine != h.engine {
            Some("hello_engine_mismatch")
        } else if hello.build_id != h.build_id {
            Some("hello_build_mismatch")
        } else if hello.test_hooks != (h.variant == Variant::Test) {
            // A product pin of a test build (or the reverse): the variant is the pin's word
            // on what the build is, never a name; the host's own hello must agree.
            Some("hello_variant_mismatch")
        } else if hello.presentation != h.presentation {
            Some("presentation_mismatch")
        } else {
            None
        };
        if let Some(reason) = fault {
            h.channel.fail(reason, None);
            return self.fail(host, out);
        }
        let mark = h.mark;
        let process = &h.process;
        let (verdict, asked) = verdict_at_hello(|| {
            process.with_live_pid(|pid| sandbox::verdict(pid, mark, &must_refuse)).unwrap_or(Err("gone"))
        });
        let verdict = verdict.map(|evidence| evidence.summary);
        let report =
            SandboxReport { required: h.require_sandbox, verdict: verdict.clone(), host_said: hello.sandboxed, asked };
        if h.require_sandbox && verdict.is_err() {
            h.channel.fail("host_not_sandboxed", None);
            return self.fail(host, out);
        }
        h.phase = Phase::Ready;
        for (line, lossy) in h.pre_ready.drain(..) {
            h.channel.send(line, lossy);
        }
        let spawn_to_hello = h.spawned_at.elapsed();
        #[cfg(all(target_os = "macos", debug_assertions, feature = "offline-gecko-peers"))]
        if h._peers.is_some() {
            eprintln!("GECKO_READY pin_us={} spawn_to_hello_us={}", h.pin_check.as_micros(), spawn_to_hello.as_micros());
        }
        out.push(SupervisorEvent::Ready {
            host,
            slot: h.slot.clone(),
            hello,
            sandbox: report,
            spawn_to_hello,
            pin_check: h.pin_check,
            tree: h.tree.clone(),
        });
    }

    /// Everything that happened since the last call: events of ready hosts (in arrival
    /// order per host), failures, reaps and deadlines. Never blocks on a host.
    pub fn poll(&mut self) -> Vec<SupervisorEvent> {
        let mut out = Vec::new();
        let now = Instant::now();
        let ids: Vec<HostId> = self.hosts.keys().copied().collect();
        for id in ids {
            let phase = self.hosts[&id].phase;
            match phase {
                Phase::Connecting => {
                    let h = &self.hosts[&id];
                    if h.channel.failure().is_some() || h.process.exited() {
                        self.fail(id, &mut out);
                    } else if let Some(hello) = h.channel.take_hello() {
                        self.ready(id, hello, &mut out);
                        if self.hosts[&id].phase == Phase::Ready {
                            self.deliver(id, now, &mut out);
                        }
                    } else if now.saturating_duration_since(h.spawned_at) > self.config.hello_deadline {
                        h.channel.fail("connect_timeout", None);
                        self.fail(id, &mut out);
                    }
                }
                Phase::Ready => self.deliver(id, now, &mut out),
                Phase::Stopping => {
                    let h = self.hosts.get_mut(&id).expect("host");
                    if h.process.reaped() {
                        let slot = h.slot.clone();
                        let left = h.process.left();
                        let now_ns = self.now_ns();
                        if let Some(s) = self.slots.get_mut(&slot) {
                            s.restart.exited(now_ns);
                            s.reaping = None;
                        }
                        self.hosts.remove(&id);
                        out.push(SupervisorEvent::Stopped { host: id, slot, left });
                    } else if !h.stop_killed
                        && (h.process.exited() || h.stop_deadline.is_some_and(|deadline| now >= deadline))
                    {
                        // The host quit (or the grace ran out): whatever of its tree is left
                        // ends now, not at the grace (a helper that does not follow the
                        // host's exit, such as a stopped zygote, held the stop 2 s; M2.4
                        // review finding 6).
                        h.stop_killed = true;
                        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
                        if let Some(group) = &h._peers {
                            if !h.process.exited() {
                                group.timing.escalate("stop_timeout");
                            }
                        }
                        h.process.kill();
                    }
                }
                Phase::Failed => self.after_failure(id, now, &mut out),
            }
        }
        out
    }

    fn deliver(&mut self, id: HostId, now: Instant, out: &mut Vec<SupervisorEvent>) {
        let (quiet_notice, quiet_kill) = (self.config.quiet_notice, self.config.quiet_kill);
        let h = self.hosts.get_mut(&id).expect("host");
        let events = h.channel.take(usize::MAX);
        if !events.is_empty() {
            // Heartbeats are not taken here: an idle host stays idle.
            h.process.busy();
        }
        for event in events {
            if let Event::Completed { id: answer, .. } = &event {
                if !h.outstanding.remove(answer) {
                    h.channel.fail("unknown_request", None);
                    return self.fail(id, out);
                }
            }
            out.push(SupervisorEvent::Event { host: id, slot: h.slot.clone(), event });
        }
        for (target, kind, req) in h.channel.take_refused() {
            out.push(SupervisorEvent::Refused { host: id, slot: h.slot.clone(), target, kind, req });
        }
        if h.channel.failure().is_some() || h.process.exited() {
            return self.fail(id, out);
        }
        let silence = h.channel.silence(now);
        if silence > quiet_kill {
            h.channel.fail("host_unresponsive", None);
            return self.fail(id, out);
        }
        let responding = silence <= quiet_notice;
        if responding != h.responding {
            h.responding = responding;
            out.push(SupervisorEvent::Responding { host: id, slot: h.slot.clone(), responding });
        }
    }

    fn after_failure(&mut self, id: HostId, now: Instant, out: &mut Vec<SupervisorEvent>) {
        let reap_deadline = self.config.reap_deadline;
        let now_ns = self.now_ns();
        let h = self.hosts.get_mut(&id).expect("host");
        let (kind, failed_at) = h.failure.expect("a failed host has a failure");
        let slot_key = h.slot.clone();
        if h.process.reaped() {
            let after = h.process.reap_took();
            let left = h.process.left();
            // How it ended (its own exit or signal, or the kill after the failure): the one
            // line a person reading the shell's log needs to tell a crash from a refusal.
            eprintln!("axio-shell: host {} ({}) ended: {:?}, {kind:?}", id.0, slot_key.engine, h.process.exit());
            let decision = match self.slots.get_mut(&slot_key) {
                Some(slot) => {
                    slot.reaping = None;
                    if h.failed_recorded {
                        Decision::WaitForUser
                    } else {
                        slot.restart.failed(now_ns, kind, true)
                    }
                }
                None => Decision::WaitForUser,
            };
            self.hosts.remove(&id);
            out.push(SupervisorEvent::Reaped { host: id, slot: slot_key, decision, after, left });
        } else if !h.reap_timeout_reported && now.saturating_duration_since(failed_at) > reap_deadline {
            h.reap_timeout_reported = true;
            h.failed_recorded = true;
            if let Some(slot) = self.slots.get_mut(&slot_key) {
                slot.reap_timed_out = true;
                slot.restart.failed(now_ns, kind, false);
            }
            out.push(SupervisorEvent::ReapTimeout { host: id, slot: slot_key });
        }
    }
}

impl Drop for Supervisor {
    /// Shut down every host and wait briefly for the reaps.
    fn drop(&mut self) {
        // A lab peer can be between admission and Mozilla's check-in when
        // the window disappears. Keep its owner and the role channel alive
        // during the normal Quit, just as on the last tab's idle timeout.
        // Start all deadlines together. Never extend an existing deadline
        // or delay termination of a failed or unverified host.
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
        let draining: Vec<_> = self.hosts.iter().filter_map(|(&id, host)| {
            (host._peers.is_some() && matches!(host.phase, Phase::Ready | Phase::Stopping)
                && host.channel.failure().is_none()).then_some(id)
        }).collect();
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
        for &id in &draining {
            self.stop_host(id);
        }
        for host in self.hosts.values() {
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
            if host._peers.is_some() && host.phase == Phase::Stopping && host.channel.failure().is_none() {
                continue;
            }
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
            if let Some(group) = &host._peers {
                // This host never reached the point where commands are
                // dispatched. Keep this distinct from a failed handshake
                // and from an ordinary Quit. No grace for unverified hosts.
                let connecting = host.phase == Phase::Connecting && !host.pre_ready.is_empty()
                    && host.channel.failure().is_none() && !host.process.exited();
                group.timing.escalate(if connecting { "connecting_drop" } else { "drop" });
            }
            host.channel.fail("shell_quit", None);
            host.process.kill();
        }
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
        for id in draining {
            let host = &self.hosts[&id];
            let left = host.stop_deadline.map(|d| d.saturating_duration_since(Instant::now())).unwrap_or_default();
            if !host.process.wait_reaped(left) {
                if let Some(group) = &host._peers {
                    group.timing.escalate("drop_timeout");
                }
                host.channel.fail("shell_quit", None);
                host.process.kill();
            }
        }
        for host in self.hosts.values() {
            host.process.wait_reaped(Duration::from_secs(2));
        }
    }
}

/// For tools and tests: writes a pin of `roots` (whole directories) to `out`.
#[allow(clippy::too_many_arguments)]
pub fn write_pin(
    out: &Path,
    engine: &str,
    variant: Variant,
    build_id: &str,
    roots: &[PathBuf],
    executable: (usize, &str),
    arguments: &[&str],
    environment: &[(&str, &str)],
    profile: &crate::pin::ProfileFiles,
) -> Result<(), String> {
    let mut list = Vec::new();
    for root in roots {
        let canonical = fs::canonicalize(root).map_err(|e| e.to_string())?;
        let files = pin::listing(&canonical)?;
        let links = pin::links(&canonical, &files)?;
        let mut entry = json!({"root": canonical, "files": files});
        if !links.is_empty() {
            entry["links"] = json!(links);
        }
        list.push(entry);
    }
    let pin = json!({
        "format": pin::FORMAT,
        "hash": pin::HASH,
        "engine": engine,
        "variant": if variant == Variant::Test { "test" } else { "product" },
        "build_id": build_id,
        "roots": list,
        "executable": {"root": executable.0, "path": executable.1},
        "arguments": arguments,
        "environment": environment.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
        "profile": {"remove": profile.remove, "write": profile.write},
    });
    fs::write(out, serde_json::to_vec_pretty(&pin).expect("json")).map_err(|e| e.to_string())
}

#[cfg(test)]
mod hello_verdict {
    use super::verdict_at_hello;

    fn asked(answers: &[Result<u8, &'static str>]) -> (Result<u8, &'static str>, u32, usize) {
        let mut next = answers.iter().copied();
        let mut calls = 0;
        let (verdict, n) = verdict_at_hello(|| {
            calls += 1;
            next.next().expect("asked more often than answered")
        });
        (verdict, n, calls)
    }

    #[test]
    fn a_thread_list_that_did_not_hold_still_is_asked_once_more() {
        assert_eq!(asked(&[Ok(1)]), (Ok(1), 1, 1));
        assert_eq!(asked(&[Err("no_profile")]), (Err("no_profile"), 1, 1));
        assert_eq!(asked(&[Err("threads_changing"), Ok(2)]), (Ok(2), 2, 2));
        assert_eq!(asked(&[Err("threads_changing"), Err("no_profile")]), (Err("no_profile"), 2, 2));
        assert_eq!(asked(&[Err("threads_changing"), Err("threads_changing")]), (Err("threads_changing"), 2, 2));
    }
}
