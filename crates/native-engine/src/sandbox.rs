//! The kernel's word on whether a host is sandboxed (contract §17a, "the shell MUST NOT take
//! the host's word for it"). `hello` may say anything; the shell asks the kernel about the
//! pid it got from `posix_spawn`, and takes each answer only when it is exactly the expected
//! one, because the kernel's answer about a process that is gone can look like "refused".
//!
//! The pid cannot name a stranger: the supervisor reaps its hosts only after
//! `waitid(WNOWAIT)` saw them exit, so a pid the shell asks about is its own child, alive or
//! a zombie, until the shell reaps it.
//!
//! **macOS** (`sandbox_check`, the rules of `native/webkit-host/mac-remote/src/sandbox_verdict.h`):
//! 1. the process is under a sandbox profile: exactly `1`;
//! 2. the profile refuses reading the folder the shell names (the user's home): exactly `1`;
//! 3. the profile allows reading `/System/Library`: exactly `0`. Every profile a process can
//!    run under allows it, and about a pid that is gone, killed or reaped the kernel answers
//!    `1` to every question (and `-1` to an operation it does not know), so neither can read
//!    as "sandboxed". Asked last, so a process that dies between the questions is caught.
//!
//! **Linux** (`/proc/<pid>/stat` and `/proc/<pid>/task/<tid>/status`):
//! 1. the process is the one the shell spawned (its start time is the one read right after
//!    the spawn) and is not a zombie;
//! 2. for **every thread** of it, `Seccomp:` is 1 (strict) or 2 (filter) and `NoNewPrivs:`
//!    is 1. Both are attributes of a thread: a host that confined its main thread after
//!    another thread started (a filter without `SECCOMP_FILTER_FLAG_TSYNC`) has that thread
//!    outside the filter. The thread list is read again after the statuses and must be the
//!    same (a thread started in between is read too, a few rounds at most), or the verdict
//!    fails closed. A thread a confined thread starts inherits both attributes;
//! 3. 1 again, asked last, so a process that died or was replaced in between is caught.
//!
//! The verdict is about the host process, not the processes it starts (an engine's content
//! processes are sandboxed by the engine, and asked about by the engine's own host).
//!
//! Landlock leaves no trace in `/proc` (kernel 7.0 on lenovo-ubuntu shows only `Seccomp`,
//! `Seccomp_filters` and `NoNewPrivs`), so a host confined by Landlock alone reads as not
//! sandboxed: fail closed. Namespaces are reported as evidence and not required.
//!
//! Neither verdict says that the profile is deny-default, only that one is on and what it
//! answers to the questions asked (contract §17a, OPEN).

use std::path::Path;

/// What the shell recorded about its child right after the spawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mark {
    /// Linux: the process's start time in clock ticks since boot (`/proc/<pid>/stat` field
    /// 22). `None` if it could not be read (the process was already gone).
    pub start_ticks: Option<u64>,
}

impl Mark {
    pub fn of(pid: i32) -> Mark {
        Mark { start_ticks: linux::stat(pid).map(|(_, start)| start) }
    }
}

/// Evidence of a sandbox the kernel confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub summary: String,
}

/// The verdict: `Ok` only when every answer is exactly the expected one, else the reason
/// (`no_profile`, `home_readable`, `no_answer`, `sandbox_check_missing`, `not_the_spawned_process`,
/// `no_new_privs_off`, `gone`).
pub fn verdict(pid: i32, mark: Mark, must_refuse: &Path) -> Result<Evidence, &'static str> {
    if pid <= 0 {
        return Err("no_profile");
    }
    platform(pid, mark, must_refuse)
}

#[cfg(target_os = "macos")]
fn platform(pid: i32, _mark: Mark, must_refuse: &Path) -> Result<Evidence, &'static str> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let home = CString::new(must_refuse.as_os_str().as_bytes()).map_err(|_| "no_profile")?;
    if must_refuse.as_os_str().is_empty() {
        return Err("no_profile");
    }
    let read = c"file-read-data";
    let check = |operation, path| crate::sys::sandbox_check(pid, operation, path);
    match check(None, None) {
        None => return Err("sandbox_check_missing"),
        Some(1) => {}
        Some(_) => return Err("no_profile"),
    }
    let home_read = check(Some(read), Some(home.as_c_str())).ok_or("sandbox_check_missing")?;
    let system_read = check(Some(read), Some(c"/System/Library")).ok_or("sandbox_check_missing")?;
    if system_read != 0 {
        return Err("no_answer"); // gone, or the kernel did not answer this question
    }
    match home_read {
        0 => Err("home_readable"),
        1 => Ok(Evidence { summary: "sandbox_check: profile on, home refused, /System/Library allowed".into() }),
        _ => Err("no_answer"),
    }
}

#[cfg(target_os = "linux")]
fn platform(pid: i32, mark: Mark, _must_refuse: &Path) -> Result<Evidence, &'static str> {
    let same = |mark: Mark| match (linux::stat(pid), mark.start_ticks) {
        (Some((state, start)), Some(expected)) if start == expected => {
            if matches!(state, 'Z' | 'X' | 'x') {
                Err("gone")
            } else {
                Ok(())
            }
        }
        (None, _) => Err("gone"),
        _ => Err("not_the_spawned_process"),
    };
    same(mark)?;
    let mut checked = std::collections::BTreeMap::new();
    let mut stable = false;
    for _ in 0..4 {
        let threads = linux::threads(pid).ok_or("gone")?;
        if threads.is_empty() {
            return Err("gone");
        }
        if threads.iter().all(|tid| checked.contains_key(tid)) && threads.len() == checked.len() {
            stable = true;
            break;
        }
        for tid in threads {
            if checked.contains_key(&tid) {
                continue;
            }
            let status = match std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/status")) {
                Ok(status) => status,
                // A thread that ended between the listing and the read: the next round
                // lists the threads again.
                Err(_) => continue,
            };
            let (seccomp, no_new_privs) = linux::confinement(&status).ok_or("no_answer")?;
            if seccomp == 0 {
                return Err("no_profile");
            }
            if !no_new_privs {
                return Err("no_new_privs_off");
            }
            checked.insert(tid, seccomp);
        }
        checked.retain(|tid, _| std::path::Path::new(&format!("/proc/{pid}/task/{tid}")).exists());
    }
    if !stable {
        return Err("threads_changing");
    }
    same(mark)?;
    let mode = checked.values().min().copied().unwrap_or(0);
    let namespaces = linux::separate_namespaces(pid);
    Ok(Evidence {
        summary: format!(
            "seccomp mode {mode} and no_new_privs on all {} threads, separate namespaces: {namespaces:?}",
            checked.len()
        ),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform(_pid: i32, _mark: Mark, _must_refuse: &Path) -> Result<Evidence, &'static str> {
    Err("sandbox_check_missing")
}

/// Parsers for `/proc`, platform-neutral so they are tested everywhere.
pub mod linux {
    /// `(state, start time)` of `/proc/<pid>/stat`, or `None`.
    pub fn stat(pid: i32) -> Option<(char, u64)> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// The command name may hold spaces and parentheses: the fields start after the last
    /// `)`. State is field 3, start time field 22.
    pub fn parse_stat(text: &str) -> Option<(char, u64)> {
        let rest = &text[text.rfind(')')? + 1..];
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let state = fields.first()?.chars().next()?;
        let start = fields.get(19)?.parse().ok()?;
        Some((state, start))
    }

    /// `(Seccomp mode, NoNewPrivs)` of `/proc/<pid>/status`; `None` unless both lines are
    /// there exactly once with a value the kernel writes.
    pub fn confinement(status: &str) -> Option<(u8, bool)> {
        let mut seccomp = None;
        let mut no_new_privs = None;
        for line in status.lines() {
            let (key, value) = line.split_once(':')?;
            let value = value.trim();
            match key {
                "Seccomp" => {
                    let mode = match value {
                        "0" => 0,
                        "1" => 1,
                        "2" => 2,
                        _ => return None,
                    };
                    if seccomp.replace(mode).is_some() {
                        return None;
                    }
                }
                "NoNewPrivs" => {
                    let on = match value {
                        "0" => false,
                        "1" => true,
                        _ => return None,
                    };
                    if no_new_privs.replace(on).is_some() {
                        return None;
                    }
                }
                _ => {}
            }
        }
        Some((seccomp?, no_new_privs?))
    }

    /// The thread ids of `pid` (`/proc/<pid>/task`), or `None` if it cannot be listed.
    pub fn threads(pid: i32) -> Option<Vec<u64>> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let mut out: Vec<u64> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .ok()?
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        out.sort_unstable();
        Some(out)
    }

    /// Which of the user, pid, net and mount namespaces differ from the shell's.
    pub fn separate_namespaces(pid: i32) -> Vec<&'static str> {
        ["user", "pid", "net", "mnt"]
            .into_iter()
            .filter(|name| {
                let theirs = std::fs::read_link(format!("/proc/{pid}/ns/{name}"));
                let ours = std::fs::read_link(format!("/proc/self/ns/{name}"));
                matches!((theirs, ours), (Ok(a), Ok(b)) if a != b)
            })
            .collect()
    }
}
