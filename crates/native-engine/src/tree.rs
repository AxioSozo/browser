//! A host's process tree where no cgroup bounds it (macOS, and Linux without a cgroup):
//! what is remembered of it while the host lives, and how it is ended ([`end`]).
//!
//! A process group is not a boundary: any process may call `setsid()` (WebKit's network
//! process is not in bubblewrap, so a compromised one can) and `killpg` then misses it. The
//! parent chain is one while the parent lives, and `setsid()` does not change a parent. But
//! a process whose parent exits goes to init (Linux; or the nearest subreaper) or launchd
//! (macOS), and the tree under the host no longer leads to it. So the end does not rely on
//! one walk:
//!
//! - **Pause.** Every process found is stopped (SIGSTOP) as it is found, and the search
//!   repeats until a round finds nothing new and everything found is stopped. A stopped
//!   process can neither fork nor exit, so the search converges even against a fork storm.
//! - **Kill.** Then SIGKILL to everything found, and the search runs again until a round
//!   finds nothing alive.
//! - **Bounded.** Both phases together end after a deadline; what is still alive then is
//!   reported (`Ended::left`), never passed over.
//!
//! What a round searches: the tree under the host (while it lives) and under every process
//! found so far, what was remembered while the host lived, and what the platform can name
//! besides:
//!
//! - **macOS**: every child of launchd whose *original* parent was a process of the tree
//!   (the pid version the parent had at the fork, `p_orig_ppidversion`, which survives the
//!   hand-over to launchd; [`crate::sys::proc_info`]). The fork watch ([`crate::process`])
//!   remembers every version each process of the tree had (a pid's version changes at each
//!   `exec`, so it also watches `NOTE_EXEC`), also once the process has exited, so a helper
//!   that daemonized (fork, the parent exits, `setsid`) is found through its dead parent. A
//!   process is named by its unique id (`p_uniqueid`), so a reused pid never matches.
//! - **Linux without a cgroup**: every process of the user whose environment holds the
//!   host's tree mark (`AXIO_HOST_TREE=<random>`, set by the supervisor in the host's
//!   environment and inherited by everything it starts; [`marked`]). A process is named by
//!   its start time and signalled through a pidfd, so a reused pid never is.
//!
//! On Linux the host is a child subreaper (the launcher sets it, and it survives `exec`), so
//! while it lives a process of its tree whose parent exits stays under it and the walk from
//! the host finds it. When the host itself dies, what it held goes to the shell (also a
//! subreaper): the end kills what the mark or the busy scan names, and
//! [`adopted_strangers`] reports the rest that came to the shell after the host started,
//! without killing it (it cannot be told from a process the shell let go).
//!
//! The root (the host) is stopped again in every pause round, since any process of the tree
//! can send it SIGCONT, and killed first, so nothing forks after the last round.
//!
//! The gaps that remain are recorded: on macOS a process whose parent forked it and exited
//! before the fork watch saw that parent or its last `exec` (that version is not known),
//! and on Linux a helper that drops the mark from its environment, leaves its session and
//! whose host dies before the busy-only scan saw it (reported, not killed). Linux with a
//! cgroup has neither: see [`crate::cgroup`].

use std::collections::HashSet;
use std::time::{Duration, Instant};

/// A process, named by its pid and an identity that a later process with the same pid
/// does not share (Linux: start time in clock ticks after boot; macOS: the unique id).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Proc {
    pub pid: i32,
    pub start: u64,
}

/// A process's state, as far as the end cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    /// Gone, or a zombie, or another process now has the pid.
    Gone,
    Stopped,
    Running,
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{Proc, Run};
    use std::collections::HashSet;
    use std::fs;
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;

    /// (parent, state, start time) of `pid`.
    fn stat(pid: i32) -> Option<(i32, char, u64)> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close = text.rfind(')')?;
        let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
        // After the name: state (field 3), ppid (4), ..., starttime (22).
        let state = fields.first()?.chars().next()?;
        let parent = fields.get(1)?.parse().ok()?;
        let start = fields.get(19)?.parse().ok()?;
        Some((parent, state, start))
    }

    pub fn run(p: Proc) -> Run {
        match stat(p.pid) {
            Some((_, state, start)) if start == p.start => match state {
                'Z' | 'X' | 'x' => Run::Gone,
                'T' | 't' => Run::Stopped,
                _ => Run::Running,
            },
            _ => Run::Gone,
        }
    }

    /// The process with `pid` now, unless it is a zombie.
    pub fn now(pid: i32) -> Option<Proc> {
        stat(pid).filter(|(_, state, _)| *state != 'Z').map(|(_, _, start)| Proc { pid, start })
    }

    /// `signal` to `p` if it is still that process (through a pidfd, so the check and the
    /// signal name the same process).
    pub fn signal(p: Proc, signal: i32) -> bool {
        let Ok(pidfd) = crate::sys::pidfd_open(p.pid) else { return false };
        if stat(p.pid).map(|(_, _, start)| start) != Some(p.start) {
            return false;
        }
        crate::sys::pidfd_signal(pidfd.as_fd(), signal).is_ok()
    }

    fn children(pid: i32) -> Option<Vec<i32>> {
        let tasks = fs::read_dir(format!("/proc/{pid}/task")).ok()?;
        let mut out = Vec::new();
        let mut any = false;
        for task in tasks.flatten() {
            if let Ok(text) = fs::read_to_string(task.path().join("children")) {
                any = true;
                out.extend(text.split_whitespace().filter_map(|c| c.parse::<i32>().ok()));
            }
        }
        any.then_some(out)
    }

    pub fn descendants(root: i32) -> Vec<Proc> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([root]);
        if let Some(mut queue) = children(root) {
            while let Some(pid) = queue.pop() {
                if !seen.insert(pid) {
                    continue;
                }
                if let Some((_, state, start)) = stat(pid) {
                    if state != 'Z' {
                        out.push(Proc { pid, start });
                    }
                    queue.extend(children(pid).unwrap_or_default());
                }
            }
            return out;
        }
        // No children files: every process's parent.
        let all: Vec<(i32, i32, char, u64)> = fs::read_dir("/proc")
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()))
                    .filter_map(|pid| stat(pid).map(|(parent, state, start)| (pid, parent, state, start)))
                    .collect()
            })
            .unwrap_or_default();
        loop {
            let more: Vec<_> = all.iter().filter(|p| seen.contains(&p.1) && !seen.contains(&p.0)).copied().collect();
            if more.is_empty() {
                return out;
            }
            for (pid, _, state, start) in more {
                seen.insert(pid);
                if state != 'Z' {
                    out.push(Proc { pid, start });
                }
            }
        }
    }

    /// Whether `p` is a zombie whose parent is this process (and still that process).
    pub fn zombie_child_of_mine(p: Proc) -> bool {
        let me = std::process::id() as i32;
        stat(p.pid).is_some_and(|(parent, state, start)| parent == me && state == 'Z' && start == p.start)
    }

    /// (session, start time) of `pid`.
    fn session(pid: i32) -> Option<(i32, u64)> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close = text.rfind(')')?;
        let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
        Some((fields.get(3)?.parse().ok()?, fields.get(19)?.parse().ok()?))
    }

    /// Live children of this process (a subreaper) that started after `since` (a host's
    /// start time), outside this process's own process group (where a plain spawn of the
    /// shell's stays), that are not hosts and not in `except`: what a dead host may have
    /// handed over that no mark or scan names. Not surely that host's, so reported, never
    /// killed.
    pub fn adopted_strangers(since: u64, except: &[Proc]) -> Vec<i32> {
        let me = std::process::id() as i32;
        let Some(mine) = group(me) else { return Vec::new() };
        children(me)
            .unwrap_or_default()
            .into_iter()
            .filter(|pid| except.iter().all(|p| p.pid != *pid) && !crate::process::live_host(*pid))
            .filter(|pid| {
                group(*pid).is_some_and(|g| g != mine)
                    && session(*pid).is_some_and(|(_, start)| start >= since)
                    && stat(*pid).is_some_and(|(_, state, _)| state != 'Z')
            })
            .collect()
    }

    /// The process group of `pid`.
    fn group(pid: i32) -> Option<i32> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let close = text.rfind(')')?;
        text[close + 1..].split_whitespace().nth(2)?.parse().ok()
    }

    /// Every live process of this user whose environment holds `mark` (`NAME=value`) as
    /// one entry. Reads `/proc/PID/environ`, which shows the environment a process was
    /// started with.
    pub fn marked(mark: &str) -> Vec<Proc> {
        let uid = crate::sys::effective_uid();
        let me = std::process::id() as i32;
        let mark = mark.as_bytes();
        let mut out = Vec::new();
        let Ok(dir) = fs::read_dir("/proc") else { return out };
        for entry in dir.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
            if pid == me || entry.metadata().map(|m| m.uid() != uid).unwrap_or(true) {
                continue;
            }
            let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) else { continue };
            if environ.split(|b| *b == 0).any(|entry| entry == mark) {
                if let Some(p) = now(pid) {
                    out.push(p);
                }
            }
        }
        out
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{Proc, Run};
    use crate::sys;
    use std::collections::HashSet;

    pub fn run(p: Proc) -> Run {
        match sys::proc_info(p.pid) {
            Some(info) if info.unique == p.start && !info.zombie => {
                if info.stopped {
                    Run::Stopped
                } else {
                    Run::Running
                }
            }
            _ => Run::Gone,
        }
    }

    /// The pid version `p` has now (it changes at each `exec`), if it is still that process.
    pub fn version(p: Proc) -> Option<i32> {
        sys::proc_info(p.pid).filter(|i| i.unique == p.start && !i.zombie).map(|i| i.version)
    }

    /// The process with `pid` now, unless it is a zombie.
    pub fn now(pid: i32) -> Option<Proc> {
        sys::proc_info(pid).filter(|i| !i.zombie).map(|i| Proc { pid, start: i.unique })
    }

    /// `signal` to `p` if it is still that process (checked just before).
    pub fn signal(p: Proc, signal: i32) -> bool {
        run(p) != Run::Gone && sys::signal(p.pid, signal).is_ok()
    }

    pub fn descendants(root: i32) -> Vec<Proc> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([root]);
        let mut queue = sys::child_pids(root);
        while let Some(pid) = queue.pop() {
            if !seen.insert(pid) {
                continue;
            }
            if let Some(info) = sys::proc_info(pid) {
                if !info.zombie {
                    out.push(Proc { pid, start: info.unique });
                }
                queue.extend(sys::child_pids(pid));
            }
        }
        out
    }

    /// Every live child of launchd of this user whose parent had a version in `parents`
    /// when it forked it: a process whose parent exited after forking it.
    pub fn orphans(parents: &HashSet<i32>) -> Vec<Proc> {
        let uid = sys::effective_uid();
        sys::child_pids(1)
            .into_iter()
            .filter_map(|pid| {
                let info = sys::proc_info(pid)?;
                (info.uid == uid && !info.zombie && parents.contains(&info.parent_version))
                    .then_some(Proc { pid, start: info.unique })
            })
            .collect()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::{Proc, Run};
    pub fn run(_: Proc) -> Run {
        Run::Gone
    }
    pub fn now(_: i32) -> Option<Proc> {
        None
    }
    pub fn signal(_: Proc, _: i32) -> bool {
        false
    }
    pub fn descendants(_: i32) -> Vec<Proc> {
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
pub use imp::{adopted_strangers, marked};
pub use imp::{descendants, now, run, signal};
#[cfg(target_os = "macos")]
pub use imp::{orphans, version};

pub fn alive(p: Proc) -> bool {
    run(p) != Run::Gone
}

/// What [`end`] did.
#[derive(Debug, Default)]
pub struct Ended {
    /// Processes found (the root not counted).
    pub found: usize,
    /// Search rounds.
    pub rounds: usize,
    /// What is still alive at the deadline, or why the search did not converge.
    pub left: Option<String>,
}

/// Ends the tree of `root` (the host, if it still lives; `None` once it has exited): pause,
/// kill, confirm (see the module doc). `seeds`: what was remembered of the tree. `more`:
/// what else the platform can name, given everything found so far. Returns once a round
/// finds nothing alive, or at `deadline`.
///
/// The root is the caller's unreaped child. Any process of the tree can send it SIGCONT, so
/// every pause round stops it again, and the pause has settled only when the root too is
/// stopped. The kill then starts with the root, so nothing forks after the last round.
pub fn end(root: Option<i32>, seeds: &[Proc], more: &mut dyn FnMut(&[Proc]) -> Vec<Proc>, deadline: Duration) -> Ended {
    let begin = Instant::now();
    let end_at = begin + deadline;
    // Pausing ends at this point even if some process is slow to show it is stopped (in an
    // uninterruptible sleep): the kill then goes ahead and the search continues.
    let pause_until = begin + deadline / 4;
    let root_proc = root.and_then(now);
    let mut members: Vec<Proc> = Vec::new();
    let mut known: HashSet<Proc> = HashSet::new();
    let mut ended = Ended::default();
    let mut killing = false;
    loop {
        ended.rounds += 1;
        if let (Some(pid), false) = (root, killing) {
            // A member may have continued it.
            let _ = crate::sys::signal(pid, libc::SIGSTOP);
        }
        let mut found: Vec<Proc> = Vec::new();
        if let Some(root) = root {
            found.extend(descendants(root));
        }
        found.extend(seeds.iter().copied().filter(|p| alive(*p)));
        let live: Vec<Proc> = members.iter().copied().filter(|p| alive(*p)).collect();
        for p in &live {
            found.extend(descendants(p.pid));
        }
        found.extend(more(&members));
        let mut new = 0;
        for p in found {
            if Some(p.pid) == root || !known.insert(p) {
                continue;
            }
            members.push(p);
            new += 1;
            signal(p, if killing { libc::SIGKILL } else { libc::SIGSTOP });
        }
        let states: Vec<Run> = members.iter().map(|p| run(*p)).collect();
        if !killing {
            let root_still = root_proc.map(run).is_none_or(|s| s != Run::Running);
            let settled = new == 0 && root_still && states.iter().all(|s| *s != Run::Running);
            if settled || Instant::now() >= pause_until {
                killing = true;
                // The root first: once it is dead it starts nothing more.
                if let Some(pid) = root {
                    let _ = crate::sys::signal(pid, libc::SIGKILL);
                }
                for (p, state) in members.iter().zip(&states) {
                    if *state != Run::Gone {
                        signal(*p, libc::SIGKILL);
                    }
                }
                continue;
            }
        } else {
            let alive: Vec<Proc> =
                members.iter().zip(&states).filter(|(_, s)| **s != Run::Gone).map(|(p, _)| *p).collect();
            if new == 0 && alive.is_empty() {
                ended.found = members.len();
                reap_adopted(&members);
                return ended;
            }
            for p in &alive {
                signal(*p, libc::SIGKILL);
            }
            if Instant::now() >= end_at {
                ended.found = members.len();
                let pids: Vec<i32> = alive.iter().map(|p| p.pid).take(16).collect();
                ended.left =
                    Some(format!("{} processes of the tree still alive after {deadline:?}: {pids:?}", alive.len()));
                reap_adopted(&members);
                return ended;
            }
        }
        // Signals take effect when a process next runs; give them a moment.
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Linux: reaps the members that died as children of this process (a shell that is a
/// subreaper adopts what a dead host left). Only members: never a child of the shell's own.
fn reap_adopted(members: &[Proc]) {
    #[cfg(target_os = "linux")]
    for p in members {
        if imp::zombie_child_of_mine(*p) {
            crate::sys::reap_adopted(p.pid);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = members;
}

/// `known` with the processes that are gone dropped and `now` added (at most 4,096).
pub fn remember(known: &mut Vec<Proc>, now: Vec<Proc>) {
    known.retain(|p| alive(*p));
    for p in now {
        if known.len() >= 4096 {
            break;
        }
        if !known.contains(&p) {
            known.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_named_and_alive() {
        let me = now(std::process::id() as i32).expect("this process");
        assert_eq!(run(me), Run::Running);
        assert!(!alive(Proc { pid: me.pid, start: me.start + 1 }), "another identity under the same pid");
    }

    /// macOS: a child that its parent left to launchd still names that parent's version.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_orphan_is_found_through_its_dead_parent() {
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 30 </dev/null >/dev/null 2>&1 & echo $$ $!"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let mut pids = text.split_whitespace().map(|p| p.parse::<i32>().unwrap());
        let (_parent, orphan) = (pids.next().unwrap(), pids.next().unwrap());
        let info = crate::sys::proc_info(orphan).expect("the orphan");
        assert_eq!(info.ppid, 1);
        let found = orphans(&HashSet::from([info.parent_version]));
        let _ = crate::sys::signal(orphan, libc::SIGKILL);
        assert!(found.iter().any(|p| p.pid == orphan), "{found:?}");
    }
}
