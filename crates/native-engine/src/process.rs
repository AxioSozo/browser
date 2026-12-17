//! A spawned engine host process: its pid, its exit, its reap (contract §15 "On any channel
//! failure", step 2, and §15.2 "Reap first").
//!
//! A watcher thread per host waits for the exit **without reaping** (`waitid(WNOWAIT)`;
//! macOS sleeps in `kqueue` `NOTE_EXIT`, so a stopped host costs nothing), then ends what is
//! left of the host's tree and reaps the host. Signals to the host are sent under the
//! process lock and only while it is not reaped, so a signal never reaches a reused pid or
//! process group. The supervisor owns this object and keeps it until the reap is seen, also
//! when a replacement channel exists: the old host's exit is never unobserved.
//!
//! The process runs in a group of its own (`POSIX_SPAWN_SETPGROUP`). What bounds the rest of
//! its tree is its [`Boundary`]:
//!
//! - **Linux, a cgroup** ([`crate::cgroup`]): the host and everything it starts are in it.
//!   [`HostProcess::kill`] writes `cgroup.kill` and kills the host, nothing more, on the
//!   caller's thread; the exit watcher waits (in `poll`) until the cgroup is empty and only
//!   then reaps. No thread or timer watches the tree while the host lives.
//! - **Linux without a cgroup** (development and tests): the host is a child subreaper
//!   (through the launcher), so its tree stays under it while it lives; the tree is
//!   remembered every 500 ms, but only while the host is busy ([`HostProcess::busy`]: the supervisor sent a command or read an event in the
//!   last [`BUSY_FOR`]). Heartbeats do not count, so an idle host is never scanned. The host's
//!   environment carries a tree mark that the end also searches for.
//! - **macOS**: the tree is remembered on each fork (`kqueue` `NOTE_FORK`), by a thread that
//!   sleeps in `kevent` with no timeout. It remembers the pid version of every process of the
//!   tree, also once it exited, so that the end finds what a dead parent handed to launchd.
//!
//! Without a cgroup the end ([`crate::tree::end`]: pause, kill, confirm, bounded) runs on
//! that tree thread, never the caller's: [`HostProcess::kill`] only stops the host (so its
//! tree stays reachable) and wakes the thread, which kills the host once its tree is
//! ended. A host that dies on its own wakes it too.
//!
//! Either way the host is reaped once its tree is ended or [`TREE_WAIT`] has passed, and
//! [`HostProcess::left`] says what could not be ended (`None`: zero processes; the
//! supervisor reports it with the reap).
//!
//! The shell must not set `SIGCHLD` to `SIG_IGN` (children would reap themselves) and must
//! not reap with `waitpid(-1)` elsewhere.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::sys;
use crate::tree;

/// Linux without a cgroup: how long after a command or an event the tree is scanned.
pub const BUSY_FOR: Duration = Duration::from_secs(5);
/// Linux without a cgroup: the scan's period while the host is busy.
pub const SCAN_EVERY: Duration = Duration::from_millis(500);
/// How long ending a host's tree may take before the host is reaped all the same and what
/// is left is reported.
pub const TREE_WAIT: Duration = Duration::from_secs(5);
/// With a cgroup: when `cgroup.kill` is written once more if the cgroup is not empty yet.
#[cfg(target_os = "linux")]
const EMPTY_WAIT: Duration = Duration::from_secs(1);

/// What bounds a host's process tree beyond its process group (see the module doc).
#[derive(Debug)]
pub enum Boundary {
    /// `mark` (`NAME=value`, in every environment of the tree) names what moved into the
    /// shell's own cgroup; `None` where nothing can move (namespaces).
    #[cfg(target_os = "linux")]
    Cgroup { cgroup: crate::cgroup::HostCgroup, mark: Option<String> },
    /// Linux: the busy-only scan, and `mark` (`NAME=value`) in every environment of the
    /// tree. macOS: the fork watch (`mark` is `None`).
    Remembered { mark: Option<String> },
}

#[derive(Debug, Default)]
struct State {
    exited: bool,
    reaped: bool,
    status: Option<i32>,
    reaped_at: Option<Instant>,
    killed_at: Option<Instant>,
    /// Linux without a cgroup: processes seen under the host by the busy scan.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    known: Vec<tree::Proc>,
    /// Linux without a cgroup: scan the tree until then.
    busy_until: Option<Instant>,
    /// Scans of the tree (Linux without a cgroup) or fork events handled (macOS), for
    /// tests and measurements.
    scans: u64,
    /// The supervisor asked for the end; the tree thread does it.
    end_requested: bool,
    /// The tree thread has ended the tree (or there is none): the host may be reaped.
    tree_done: bool,
    /// What the end could not do, for the report.
    left: Vec<String>,
}

type Shared = Arc<(Mutex<State>, Condvar)>;
type Wake = Arc<dyn Fn() + Send + Sync>;

pub struct HostProcess {
    pid: i32,
    shared: Shared,
    boundary: Arc<Boundary>,
    /// Wakes the tree thread, if the host has one.
    tree: Option<Wake>,
}

impl std::fmt::Debug for HostProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostProcess").field("pid", &self.pid).field("boundary", &self.boundary).finish()
    }
}

/// How a host ended, from its wait status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    fn of(status: i32) -> Exit {
        if libc::WIFSIGNALED(status) {
            Exit::Signal(libc::WTERMSIG(status))
        } else {
            Exit::Code(libc::WEXITSTATUS(status))
        }
    }
}

/// The hosts of this process that are not reaped yet (every supervisor's): not strangers.
static LIVE: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// Whether `pid` is a host of this process that is not reaped yet.
pub fn live_host(pid: i32) -> bool {
    LIVE.lock().map(|l| l.contains(&pid)).unwrap_or(false)
}

/// Kills the host and its group (the caller holds the lock and the host is not reaped).
fn kill_host(pid: i32) {
    let _ = sys::signal_group(pid, libc::SIGKILL);
    let _ = sys::signal(pid, libc::SIGKILL);
}

impl HostProcess {
    /// Keep the same reaping lock and tree watch while the Mac offline lab
    /// owns additional peers. No second waiter or independent pid handle.
    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(debug_assertions, feature = "offline-gecko-peers"))))]
    pub(crate) fn peer_owner(&self) -> Self {
        Self { pid: self.pid, shared: self.shared.clone(), boundary: self.boundary.clone(), tree: self.tree.clone() }
    }

    /// Starts watching child `pid`, which was spawned inside `boundary` (its cgroup) or
    /// not. `wake` is called once the host is reaped.
    pub fn watch(pid: i32, boundary: Boundary, wake: impl Fn() + Send + 'static) -> HostProcess {
        if let Ok(mut live) = LIVE.lock() {
            live.push(pid);
        }
        let shared: Shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let boundary = Arc::new(boundary);
        let tree = match &*boundary {
            #[cfg(target_os = "linux")]
            Boundary::Cgroup { .. } => None,
            #[cfg(target_os = "linux")]
            Boundary::Remembered { mark } => Some(Self::scan_while_busy(pid, mark.clone(), shared.clone())),
            #[cfg(target_os = "macos")]
            Boundary::Remembered { .. } => Self::watch_forks(pid, shared.clone()),
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            Boundary::Remembered { .. } => None,
        };
        if tree.is_none() {
            shared.0.lock().expect("process state").tree_done = true;
        }
        let watcher = shared.clone();
        let fence = boundary.clone();
        let tree_wake = tree.clone();
        std::thread::Builder::new()
            .name(format!("axio-host-{pid}-exit"))
            .spawn(move || {
                // A pid that is not our child (impossible here) is treated as gone.
                let _ = sys::wait_exit_keep(pid);
                let (lock, cv) = &*watcher;
                let mut state = lock.lock().expect("process state");
                state.exited = true;
                // The leader is a zombie, so its group id still names its group.
                #[cfg(target_os = "linux")]
                if let Boundary::Cgroup { cgroup, .. } = &*fence {
                    if let Err(e) = cgroup.kill() {
                        state.left.push(format!("cgroup.kill: {e}"));
                    }
                }
                let _ = sys::signal_group(pid, libc::SIGKILL);
                cv.notify_all();
                drop(state);
                if let Some(wake) = &tree_wake {
                    wake();
                }
                // Zero processes before the reap (T3). Not under the lock: the shell's
                // thread asks the state on every refresh. The zombie keeps the pid and group.
                #[cfg(target_os = "linux")]
                let left = match &*fence {
                    Boundary::Cgroup { cgroup, mark } => Self::empty_cgroup(cgroup, mark.as_deref()),
                    Boundary::Remembered { .. } => Vec::new(),
                };
                #[cfg(not(target_os = "linux"))]
                let left: Vec<String> = Vec::new();
                let mut state = lock.lock().expect("process state");
                let deadline = TREE_WAIT + Duration::from_secs(1);
                let (waited, timeout) =
                    cv.wait_timeout_while(state, deadline, |s| !s.tree_done).expect("process state");
                state = waited;
                if timeout.timed_out() {
                    state.left.push(format!("the tree thread did not finish within {deadline:?}"));
                }
                state.left.extend(left);
                if let Ok(Some(status)) = sys::reap(pid) {
                    state.status = Some(status);
                }
                if let Ok(mut live) = LIVE.lock() {
                    live.retain(|p| *p != pid);
                }
                state.reaped = true;
                state.reaped_at = Some(Instant::now());
                cv.notify_all();
                drop(state);
                drop(fence);
                wake();
            })
            .expect("spawn the exit watcher");
        HostProcess { pid, shared, boundary, tree }
    }

    /// With a cgroup, after the host's exit: waits until the cgroup is empty (killing it
    /// once more after [`EMPTY_WAIT`]), then removes it. Returns what is left.
    #[cfg(target_os = "linux")]
    fn empty_cgroup(cgroup: &crate::cgroup::HostCgroup, mark: Option<&str>) -> Vec<String> {
        let mut left = Vec::new();
        let mut empty = cgroup.wait_empty(EMPTY_WAIT);
        if !empty {
            if let Err(e) = cgroup.kill() {
                left.push(format!("cgroup.kill: {e}"));
            }
            empty = cgroup.wait_empty(TREE_WAIT - EMPTY_WAIT);
            if !empty {
                left.push(format!(
                    "the host's cgroup still holds processes after {TREE_WAIT:?}: {:?}",
                    cgroup.pids().into_iter().take(16).collect::<Vec<_>>()
                ));
            }
        }
        let strays = mark.map(|mark| cgroup.strays(mark)).unwrap_or_default();
        if !strays.is_empty() {
            left.push(format!(
                "processes of this host's tree moved into the shell's own cgroup: {:?}",
                strays.into_iter().take(16).collect::<Vec<_>>()
            ));
        }
        if empty {
            if let Err(e) = cgroup.remove() {
                left.push(format!("the host's cgroup {} was not removed: {e}", cgroup.dir().display()));
            }
        }
        left
    }

    /// Records the end of the tree thread's work: kills the host if the supervisor asked
    /// for it and it still lives, and lets the exit watcher reap.
    fn tree_ended(pid: i32, shared: &Shared, ended: tree::Ended) {
        let (lock, cv) = &**shared;
        let mut state = lock.lock().expect("process state");
        state.left.extend(ended.left);
        if !state.reaped {
            kill_host(pid);
        }
        state.tree_done = true;
        cv.notify_all();
    }

    /// Linux without a cgroup: remembers the tree every [`SCAN_EVERY`] while the host is
    /// busy, otherwise sleeps on the condition variable with no timeout; ends the tree
    /// when asked or when the host exits. Returns what wakes it.
    #[cfg(target_os = "linux")]
    fn scan_while_busy(pid: i32, mark: Option<String>, shared: Shared) -> Wake {
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name(format!("axio-host-{pid}-tree"))
            .spawn(move || {
                let shared = thread_shared;
                let started = tree::now(pid);
                let (lock, cv) = &*shared;
                let wants_end = |s: &State| s.exited || s.end_requested;
                loop {
                    let mut state = lock.lock().expect("process state");
                    state = cv
                        .wait_while(state, |s| !wants_end(s) && !s.busy_until.is_some_and(|t| t > Instant::now()))
                        .expect("process state");
                    if wants_end(&state) {
                        let root = (!state.exited).then_some(pid);
                        let seeds = state.known.clone();
                        drop(state);
                        let mut more = |_: &[tree::Proc]| mark.as_deref().map(tree::marked).unwrap_or_default();
                        let mut ended = tree::end(root, &seeds, &mut more, TREE_WAIT);
                        // A host that died on its own handed what it held (a subreaper) to the
                        // shell (one too). A host the supervisor ends is alive until its tree
                        // is ended, so nothing of its tree comes to the shell before: no
                        // stranger is this host's then.
                        if let (Some(host), None) = (started, root) {
                            let strangers = tree::adopted_strangers(host.start, &seeds);
                            if !strangers.is_empty() {
                                let line = format!(
                                    "this host died, and processes came to the shell that started after it and that the fallback cannot tell from the shell's own children (not killed): {:?}",
                                    strangers.into_iter().take(16).collect::<Vec<_>>()
                                );
                                ended.left = Some(ended.left.map(|l| format!("{l}; {line}")).unwrap_or(line));
                            }
                        }
                        return Self::tree_ended(pid, &shared, ended);
                    }
                    drop(state);
                    let now = tree::descendants(pid);
                    let mut state = lock.lock().expect("process state");
                    if !wants_end(&state) {
                        tree::remember(&mut state.known, now);
                        state.scans += 1;
                        drop(cv.wait_timeout_while(state, SCAN_EVERY, |s| !wants_end(s)).expect("process state"));
                    }
                }
            })
            .expect("spawn the tree watcher");
        Arc::new(move || shared.1.notify_all())
    }

    /// macOS: remembers each process under the host when its parent forks (`kqueue`
    /// `NOTE_FORK`), with the version of every pid the tree ever had; the thread sleeps in
    /// `kevent`, and ends the tree when asked ([`sys::ProcQueue::trigger`]) or when the
    /// host exits. Returns what wakes it, or `None` if no kqueue could be made.
    #[cfg(target_os = "macos")]
    fn watch_forks(pid: i32, shared: Shared) -> Option<Wake> {
        use std::collections::{HashMap, HashSet};
        let queue = match sys::ProcQueue::new().and_then(|q| q.watch(pid).map(|()| q)) {
            Ok(queue) => Arc::new(queue),
            Err(e) => {
                shared.0.lock().expect("process state").left.push(format!("no fork watch: {e}"));
                return None;
            }
        };
        let reader = queue.clone();
        std::thread::Builder::new()
            .name(format!("axio-host-{pid}-tree"))
            .spawn(move || {
                let queue = reader;
                let mut watched: HashMap<i32, tree::Proc> = HashMap::new();
                // Every pid version any process of the tree had (an orphan names the version
                // its parent had when it forked it).
                let mut versions: HashSet<i32> = HashSet::new();
                if let Some(host) = tree::now(pid) {
                    versions.extend(tree::version(host));
                }
                // Each new child of `parent`, watched before its own children are listed, so
                // a fork between the two is reported.
                let add = |parent: i32, watched: &mut HashMap<i32, tree::Proc>, versions: &mut HashSet<i32>| {
                    let mut queue_of = vec![parent];
                    while let Some(at) = queue_of.pop() {
                        for child in sys::child_pids(at) {
                            if watched.get(&child).is_some_and(|p| tree::alive(*p)) {
                                continue;
                            }
                            let Some(p) = tree::now(child) else { continue };
                            if queue.watch(child).is_ok() {
                                watched.insert(child, p);
                            }
                            versions.extend(tree::version(p));
                            queue_of.push(child);
                        }
                    }
                };
                // What the host forked before the watch was in place.
                add(pid, &mut watched, &mut versions);
                let (lock, _) = &*shared;
                loop {
                    let events = match queue.wait() {
                        Ok(events) => events,
                        Err(e) => {
                            // No more fork reports: end with what is known, once asked.
                            let (lock, cv) = &*shared;
                            let mut state = lock.lock().expect("process state");
                            state.left.push(format!("the fork watch failed: {e}"));
                            drop(cv.wait_while(state, |s| !s.exited && !s.end_requested).expect("process state"));
                            vec![sys::ProcEvent::Woken]
                        }
                    };
                    let mut forks = 0;
                    for event in &events {
                        match event {
                            sys::ProcEvent::Exec(p) => {
                                if let Some(proc) =
                                    watched.get(p).copied().or_else(|| (*p == pid).then(|| tree::now(pid)).flatten())
                                {
                                    versions.extend(tree::version(proc));
                                }
                            }
                            sys::ProcEvent::Fork(parent) => {
                                forks += 1;
                                add(*parent, &mut watched, &mut versions);
                            }
                            sys::ProcEvent::Exit(p) if *p != pid => {
                                watched.remove(p);
                            }
                            _ => {}
                        }
                    }
                    let state = lock.lock().expect("process state");
                    let (exited, asked) = (state.exited, state.end_requested);
                    drop(state);
                    let host_gone = exited || events.contains(&sys::ProcEvent::Exit(pid));
                    if host_gone || asked {
                        let root = (!host_gone).then_some(pid);
                        let seeds: Vec<tree::Proc> = watched.values().copied().collect();
                        let mut more = |members: &[tree::Proc]| {
                            versions.extend(members.iter().filter_map(|p| tree::version(*p)));
                            tree::orphans(&versions)
                        };
                        let ended = tree::end(root, &seeds, &mut more, TREE_WAIT);
                        return Self::tree_ended(pid, &shared, ended);
                    }
                    if forks > 0 {
                        lock.lock().expect("process state").scans += forks;
                    }
                }
            })
            .expect("spawn the tree watcher");
        Some(Arc::new(move || {
            let _ = queue.trigger();
        }))
    }

    /// The supervisor sent the host a command or read an event from it: without a cgroup,
    /// the tree is scanned for the next [`BUSY_FOR`] (Linux). Cheap; a no-op otherwise.
    pub fn busy(&self) {
        if !cfg!(target_os = "linux") || !matches!(*self.boundary, Boundary::Remembered { .. }) {
            return;
        }
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().expect("process state");
        let until = Instant::now() + BUSY_FOR;
        let was_idle = !state.busy_until.is_some_and(|t| t > Instant::now());
        state.busy_until = Some(until);
        if was_idle {
            cv.notify_all();
        }
    }

    /// Scans of the tree so far (Linux without a cgroup), fork events handled (macOS).
    pub fn scans(&self) -> u64 {
        self.shared.0.lock().expect("process state").scans
    }

    /// The host's boundary.
    pub fn boundary(&self) -> &Boundary {
        &self.boundary
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// Ends the host and its tree, unless it was reaped already. Idempotent, and never
    /// waits for the tree: with a cgroup it writes `cgroup.kill` and kills the host; without
    /// one it stops the host and hands the end to the tree thread. The exit watcher then
    /// reaps the host once its tree is ended.
    pub fn kill(&self) {
        let (lock, _) = &*self.shared;
        let mut state = lock.lock().expect("process state");
        if state.reaped {
            return;
        }
        state.killed_at.get_or_insert_with(Instant::now);
        #[cfg(target_os = "linux")]
        if let Boundary::Cgroup { cgroup, .. } = &*self.boundary {
            if let Err(e) = cgroup.kill() {
                state.left.push(format!("cgroup.kill: {e}"));
            }
        }
        match &self.tree {
            Some(wake) if !state.tree_done => {
                if !state.end_requested {
                    state.end_requested = true;
                    // Stopped, it forks nothing and its tree stays under it for the end.
                    let _ = sys::signal(self.pid, libc::SIGSTOP);
                }
                drop(state);
                wake();
            }
            _ => kill_host(self.pid),
        }
    }

    /// Sends `signal` to the host only (for a graceful stop), unless it was reaped.
    pub fn signal(&self, signal: i32) {
        let (lock, _) = &*self.shared;
        let state = lock.lock().expect("process state");
        if !state.reaped {
            let _ = sys::signal(self.pid, signal);
        }
    }

    pub fn exited(&self) -> bool {
        self.shared.0.lock().expect("process state").exited
    }

    pub fn reaped(&self) -> bool {
        self.shared.0.lock().expect("process state").reaped
    }

    /// Once reaped: what of the host's tree could not be ended (`None`: zero processes
    /// were left).
    pub fn left(&self) -> Option<String> {
        let state = self.shared.0.lock().expect("process state");
        (!state.left.is_empty()).then(|| state.left.join("; "))
    }

    pub fn exit(&self) -> Option<Exit> {
        self.shared.0.lock().expect("process state").status.map(Exit::of)
    }

    /// Time from the kill to the reap, once both happened.
    pub fn reap_took(&self) -> Option<Duration> {
        let state = self.shared.0.lock().expect("process state");
        Some(state.reaped_at?.saturating_duration_since(state.killed_at?))
    }

    /// Blocks until the host is reaped or `timeout` passes (tests and shutdown only; the
    /// shell's own thread never waits on a host).
    pub fn wait_reaped(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.shared;
        let state = lock.lock().expect("process state");
        let (state, _) = cv.wait_timeout_while(state, timeout, |s| !s.reaped).expect("process state");
        state.reaped
    }

    /// Runs `f` with the pid while the host is certainly not reaped (so the pid names it),
    /// or returns `None`.
    pub fn with_live_pid<T>(&self, f: impl FnOnce(i32) -> T) -> Option<T> {
        let (lock, _) = &*self.shared;
        let state = lock.lock().expect("process state");
        if state.reaped {
            return None;
        }
        Some(f(self.pid))
    }
}
