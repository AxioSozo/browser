//! The M2.4 re-check's Linux tests (the real host under the product policies): the shell's
//! stop while one helper of each kind is stopped, and the host's kill of stopped helpers on
//! `quit` never reaching a process outside its own tree.
//!   systemd-run --user --scope -p Delegate=yes env AXIO_CEF_HOST=<out>/AxioChromiumHost2 \
//!     cargo test --release -p native-compositor --test cef_linux_recheck -- --ignored --test-threads 1 --nocapture
#![cfg(target_os = "linux")]
#![allow(dead_code, unused_imports)]

mod support;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use native_shell::{NavCause, ShellEvent};
use support::*;

fn fixture() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let body =
                    "<!doctype html><title>p</title><style>html,body{margin:0;height:100%;background:#ff0000}</style>";
                let mut stream = stream;
                let _ = stream.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                        .as_bytes(),
                );
            });
        }
    });
    port
}

fn host() -> PathBuf {
    PathBuf::from(std::env::var("AXIO_CEF_HOST").expect("AXIO_CEF_HOST"))
}

/// Opens `n` tabs on different sites and waits until the last is shown uncovered.
fn open(f: &mut Fx, port: u16, n: usize) -> Vec<native_shell::TabId> {
    let mut tabs = Vec::new();
    for i in 0..n {
        let want = format!("http://site{i}.test:{port}/");
        let tab = f.shell.open_tab(chromium_slot(), &want, NavCause::User, true).unwrap();
        f.c.select(&mut f.shell, tab);
        f.until_for(40, |f| {
            let last = f.frames.last()?;
            (last.url == want && !last.report.covered).then_some(())
        });
        tabs.push(tab);
    }
    tabs
}

/// The host's cgroup, or `None` under the development fallback (AXIO_DEV_TREE=fallback
/// outside a delegated scope).
fn cgroup(f: &Fx) -> Option<PathBuf> {
    let tree = f
        .seen
        .iter()
        .find_map(|e| match e {
            ShellEvent::HostReady { tree, .. } => Some(tree.clone()),
            _ => None,
        })
        .expect("ready");
    eprintln!("REVIEW tree {tree}");
    let rest = tree.strip_prefix("cgroup ")?;
    Some(PathBuf::from(rest.split(',').next().unwrap()))
}

/// Every process of the host's tree: its cgroup's, or (no cgroup) every process running a
/// program of the host's directory.
fn pids(cgroup: &Option<PathBuf>) -> Vec<i32> {
    if let Some(dir) = cgroup {
        return std::fs::read_to_string(dir.join("cgroup.procs"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
    }
    let dir = host().parent().unwrap().to_path_buf();
    let mut out: Vec<i32> = std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse::<i32>().ok())
        .filter(|pid| std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe.starts_with(&dir)))
        .collect();
    out.sort();
    out
}

fn cmdline(pid: i32) -> String {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    String::from_utf8_lossy(&raw).replace('\0', " ")
}

fn kind(pid: i32) -> String {
    let c = cmdline(pid);
    let name = match c.split_whitespace().find_map(|a| a.strip_prefix("--type=")) {
        Some(t) => t.to_owned(),
        None => "browser".to_owned(),
    };
    match c.split_whitespace().find_map(|a| a.strip_prefix("--utility-sub-type=")) {
        Some(sub) => format!("{name}:{sub}"),
        None => name,
    }
}

fn status(pid: i32, key: &str) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            l.strip_prefix(key).map(|v| v.trim_start_matches(':').split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .unwrap_or_default()
}

fn ns(pid: i32, name: &str) -> String {
    std::fs::read_link(format!("/proc/{pid}/ns/{name}"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|e| e.to_string())
}

fn alive(pid: i32, was: &str) -> bool {
    // Alive and still the same program (not a zombie, not a reused pid).
    let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let zombie = state.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z'));
    !state.is_empty() && !zombie && (cmdline(pid).is_empty() || cmdline(pid) == was)
}

fn ended(f: &mut Fx, from: usize, secs: u64) -> Option<String> {
    f.until_for(secs, |f| {
        f.seen[from..].iter().find_map(|e| match e {
            ShellEvent::HostEnded { left, .. } => Some(left.clone()),
            _ => None,
        })
    })
}

fn left_alive(procs: &[(i32, String, String)]) -> Vec<(i32, String)> {
    procs.iter().filter(|(pid, _, was)| alive(*pid, was)).map(|(pid, k, _)| (*pid, k.clone())).collect()
}

fn stop_with_stopped(kinds: &[&str]) -> (u128, Option<String>, Vec<(i32, String)>, usize) {
    let port = fixture();
    let mut f = fx_chromium(&host());
    let tabs = open(&mut f, port, 1);
    let dir = cgroup(&f);
    let procs: Vec<(i32, String, String)> = pids(&dir).into_iter().map(|p| (p, kind(p), cmdline(p))).collect();
    let stopped: Vec<i32> =
        procs.iter().filter(|(_, k, _)| kinds.iter().any(|want| k.starts_with(want))).map(|(p, _, _)| *p).collect();
    for pid in &stopped {
        unsafe { libc::kill(*pid, libc::SIGSTOP) };
    }
    f.shell.close_tab(tabs[0]);
    let from = f.seen.len();
    let began = Instant::now();
    assert_eq!(f.shell.stop_idle_hosts(), 1);
    let left = ended(&mut f, from, 30);
    let took = began.elapsed().as_millis();
    let alive_now = left_alive(&procs);
    for (pid, _) in &alive_now {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    (took, left, alive_now, stopped.len())
}

/// Finding 6 was fixed for zygotes by name. The same stop with another helper stopped.
#[test]
#[ignore = "needs AXIO_CEF_HOST (the Chromium host's test build, Linux)"]
fn the_shells_stop_with_one_stopped_helper_of_each_kind() {
    let mut slow = Vec::new();
    for kinds in [&["zygote"][..], &["renderer"][..], &["gpu-process"][..], &["utility"][..]] {
        let (took, left, alive_now, n) = stop_with_stopped(kinds);
        eprintln!(
            "RECHECK stop {{\"stopped\":{kinds:?},\"count\":{n},\"left\":{left:?},\"stop_to_ended_ms\":{took},\"alive_at_ended\":{alive_now:?}}}"
        );
        assert_eq!(left, None);
        assert!(alive_now.is_empty());
        if n > 0 && took >= 1500 {
            slow.push((kinds[0].to_owned(), took));
        }
    }
    assert!(slow.is_empty(), "the stop ran to the grace with a stopped helper: {slow:?}");
}

/// A stopped process that says `--type=zygote` but is not the host's (the test's own child)
/// must survive the host's `quit`.
#[test]
#[ignore = "needs AXIO_CEF_HOST (the Chromium host's test build, Linux)"]
fn the_quit_does_not_kill_a_stopped_zygote_that_is_not_the_hosts() {
    let mut bystander = std::process::Command::new("python3")
        .args(["-c", "import time; time.sleep(120)", "--type=zygote"])
        .spawn()
        .unwrap();
    let pid = bystander.id() as i32;
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let (took, left, alive_now, n) = stop_with_stopped(&["zygote"]);
    std::thread::sleep(Duration::from_millis(500));
    let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let survived = bystander.try_wait().unwrap().is_none();
    eprintln!(
        "RECHECK bystander {{\"cmdline\":{:?},\"survived\":{survived},\"stat\":{:?},\"zygotes_stopped\":{n},\"stop_to_ended_ms\":{took},\"left\":{left:?},\"alive_at_ended\":{alive_now:?}}}",
        cmdline(pid),
        state.split(' ').nth(2)
    );
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(survived, "the host killed a process outside its tree");
}
