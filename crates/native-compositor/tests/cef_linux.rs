//! The real Chromium host on Linux under the product policies (a cgroup and
//! `axio-host-launch --namespaces`): the M2.4 review's probes, kept as tests.
//!   systemd-run --user --scope -p Delegate=yes env AXIO_CEF_HOST=<out>/AxioChromiumHost2 \
//!     cargo test --release -p native-compositor --test cef_linux -- --ignored --test-threads 1 --nocapture
//! 1. what the kernel says about every process of the host's tree (namespaces, seccomp,
//!    no_new_privs, capabilities) and what each can see of the user's files;
//! 2. the host killed while every helper is stopped: zero processes?
//! 3. the shell's stop while the zygotes are stopped ("left to follow the host's exit").
#![cfg(target_os = "linux")]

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

#[test]
#[ignore = "needs AXIO_CEF_HOST (the Chromium host's test build, Linux)"]
fn what_the_kernel_says_about_the_tree() {
    let home = std::env::var("HOME").unwrap();
    let secret = Path::new(&home).join("review-alice-notes.txt");
    std::fs::write(&secret, "made-up text for the review\n").unwrap();
    let uid = unsafe { libc::getuid() };
    let port = fixture();
    let mut f = fx_chromium(&host());
    open(&mut f, port, 2);
    f.run_for(Duration::from_millis(500));
    let dir = cgroup(&f);
    let mine = |name: &str| ns(std::process::id() as i32, name);
    let mut renderers = 0;
    let mut weak = Vec::new();
    for pid in pids(&dir) {
        let k = kind(pid);
        let sees = |path: &str| std::fs::metadata(format!("/proc/{pid}/root{path}")).is_ok();
        let reads_secret = std::fs::read(format!("/proc/{pid}/root{}", secret.display())).is_ok();
        let run_user: Vec<String> = std::fs::read_dir(format!("/proc/{pid}/root/run/user/{uid}"))
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        let same = |name: &str| ns(pid, name) == mine(name);
        eprintln!(
            "REVIEW proc {{\"pid\":{pid},\"kind\":\"{k}\",\"Seccomp\":\"{}\",\"NoNewPrivs\":\"{}\",\"CapEff\":\"{}\",\"NSpid\":\"{}\",\
             \"shell_user_ns\":{},\"shell_pid_ns\":{},\"shell_net_ns\":{},\"shell_mnt_ns\":{},\"sees_home\":{},\"reads_file_in_home\":{reads_secret},\
             \"sees_etc_passwd\":{},\"run_user\":{run_user:?}}}",
            status(pid, "Seccomp"),
            status(pid, "NoNewPrivs"),
            status(pid, "CapEff"),
            status(pid, "NSpid"),
            same("user"),
            same("pid"),
            same("net"),
            same("mnt"),
            sees(&home),
            sees("/etc/passwd"),
        );
        if k == "renderer" {
            renderers += 1;
            if status(pid, "Seccomp") != "2"
                || status(pid, "NoNewPrivs") != "1"
                || same("net")
                || same("pid")
                || reads_secret
            {
                weak.push(pid);
            }
        }
    }
    let _ = std::fs::remove_file(&secret);
    assert!(renderers >= 2, "{renderers} renderers");
    assert!(
        weak.is_empty(),
        "renderers not in seccomp/no_new_privs/own pid+net namespaces, or reading the home: {weak:?}"
    );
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

#[test]
#[ignore = "needs AXIO_CEF_HOST (the Chromium host's test build, Linux)"]
fn the_host_killed_while_its_helpers_are_stopped_leaves_zero_processes() {
    let port = fixture();
    let mut f = fx_chromium(&host());
    open(&mut f, port, 2);
    let dir = cgroup(&f);
    let procs: Vec<(i32, String, String)> = pids(&dir).into_iter().map(|p| (p, kind(p), cmdline(p))).collect();
    let browser = procs.iter().find(|(_, k, _)| k == "browser").expect("the host").0;
    for (pid, k, _) in &procs {
        if k != "browser" {
            unsafe { libc::kill(*pid, libc::SIGSTOP) };
        }
    }
    let from = f.seen.len();
    let began = Instant::now();
    unsafe { libc::kill(browser, libc::SIGKILL) };
    let left = ended(&mut f, from, 20);
    let took = began.elapsed();
    let alive_now = left_alive(&procs);
    std::thread::sleep(Duration::from_millis(500));
    let alive_later = left_alive(&procs);
    eprintln!(
        "REVIEW kill {{\"processes\":{},\"left\":{left:?},\"ended_after_ms\":{},\"alive_at_ended\":{alive_now:?},\"alive_500ms_later\":{alive_later:?}}}",
        procs.len(),
        took.as_millis()
    );
    for (pid, _) in &alive_later {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    assert_eq!(left, None);
    assert!(alive_now.is_empty(), "alive when the shell said HostEnded: {alive_now:?}");
}

#[test]
#[ignore = "needs AXIO_CEF_HOST (the Chromium host's test build, Linux)"]
fn the_shells_stop_with_stopped_zygotes_leaves_zero_processes() {
    let port = fixture();
    let mut f = fx_chromium(&host());
    let tabs = open(&mut f, port, 1);
    let dir = cgroup(&f);
    let procs: Vec<(i32, String, String)> = pids(&dir).into_iter().map(|p| (p, kind(p), cmdline(p))).collect();
    let zygotes: Vec<i32> = procs.iter().filter(|(_, k, _)| k == "zygote").map(|(p, _, _)| *p).collect();
    for pid in &zygotes {
        unsafe { libc::kill(*pid, libc::SIGSTOP) };
    }
    f.shell.close_tab(tabs[0]);
    let from = f.seen.len();
    let began = Instant::now();
    assert_eq!(f.shell.stop_idle_hosts(), 1);
    let left = ended(&mut f, from, 30);
    let took = began.elapsed();
    let alive_now = left_alive(&procs);
    eprintln!(
        "REVIEW stop {{\"zygotes_stopped\":{},\"left\":{left:?},\"stop_to_ended_ms\":{},\"alive_at_ended\":{alive_now:?},\"failed\":{}}}",
        zygotes.len(),
        took.as_millis(),
        f.seen.iter().any(|e| matches!(e, ShellEvent::HostFailed { .. }))
    );
    for (pid, _) in &alive_now {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    assert_eq!(left, None);
    assert!(alive_now.is_empty(), "alive when the shell said HostEnded: {alive_now:?}");
    assert!(took < Duration::from_millis(1500), "the stop took {took:?} with stopped zygotes");
}
