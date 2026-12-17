//! Numbers for the record (`--ignored`, one at a time): the supervisor's idle CPU with one
//! host, host death noticed, and stop to zero processes. Only the supervisor's public API
//! of `native/main` is used, so the same file measures the code before this change.
//!
//!   cargo test -p native-engine --test tree_bench -- --ignored --nocapture --test-threads=1
//!
//! BENCH_CHILDREN (4) sleep children, BENCH_SLEEPERS (0) children of BENCH_THREADS (30)
//! threads each (a tree shaped like an engine's: few processes, many threads),
//! BENCH_WINDOW (20) seconds. The development tree policies (a cgroup where one can be made,
//! else the fallback): a release run needs `--features dev-tree`.

mod support;

use std::time::{Duration, Instant};

use native_engine::{Command, HostId, Supervisor, SupervisorConfig, SupervisorEvent};
use native_surface::restart::Start;
use serde_json::{json, Value};
use support::*;

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// The supervisor's own deadlines, the development tree policies.
fn bench_config() -> SupervisorConfig {
    SupervisorConfig {
        allow_test_hosts: true,
        tree: native_engine::TreePolicy::Cgroup,
        confine: native_engine::Confine::Best,
        ..SupervisorConfig::default()
    }
}

/// A ready host with BENCH_CHILDREN children and BENCH_SLEEPERS many-thread children.
/// Returns their pids too.
fn host_with_tree(fake: &Fake, config: SupervisorConfig) -> (Supervisor, HostId, Vec<i32>) {
    let mut sup = supervisor_with(fake, config);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    let (children, sleepers) = (env("BENCH_CHILDREN", 4), env("BENCH_SLEEPERS", 0));
    for _ in 0..children {
        sup.send(host, Command::Test(json!({"spawn_child": true})));
    }
    for _ in 0..sleepers {
        sup.send(host, Command::Test(json!({"spawn_sleeper": env("BENCH_THREADS", 30)})));
    }
    let end = Instant::now() + Duration::from_secs(10);
    let pids = loop {
        let pids: Vec<i32> = log_lines(fake)
            .iter()
            .filter_map(|l| l.get("child").or(l.get("sleeper")).and_then(Value::as_i64))
            .map(|p| p as i32)
            .collect();
        if pids.len() as u64 >= children + sleepers {
            break pids;
        }
        assert!(Instant::now() < end, "the tree did not start");
        std::thread::sleep(Duration::from_millis(10));
    };
    run_for(&mut sup, Duration::from_millis(300), &mut seen);
    (sup, host, pids)
}

/// CPU time of this process (ns), and per thread on Linux (name, ns).
fn cpu() -> (u64, Vec<(i32, String, u64)>) {
    let mut threads = Vec::new();
    if cfg!(target_os = "linux") {
        for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
            let tid: i32 = task.file_name().to_str().unwrap().parse().unwrap();
            let ns = std::fs::read_to_string(task.path().join("schedstat"))
                .ok()
                .and_then(|s| s.split_whitespace().next()?.parse().ok())
                .unwrap_or(0);
            let name = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default().trim().to_owned();
            threads.push((tid, name, ns));
        }
        return (threads.iter().map(|t| t.2).sum(), threads);
    }
    // macOS: the whole process (ps reports user + system time).
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "time=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    // [[hh:]mm:]ss.ss
    let secs = text.split(':').fold(0.0, |acc, part| acc * 60.0 + part.parse::<f64>().unwrap_or(0.0));
    ((secs * 1e9) as u64, threads)
}

/// The supervisor's idle CPU with one host whose tree holds BENCH_CHILDREN + BENCH_SLEEPERS
/// children: a UI-like loop (sleep on the waker, 1 s fallback, then poll), after 6 s of
/// quiet (longer than any busy window), over BENCH_WINDOW seconds. Proven idle: no event
/// arrived in the window (heartbeats are not events).
#[test]
#[ignore]
fn idle_cpu() {
    let fake = fake("good", &["--heartbeat-ms", "1000"]);
    let (mut sup, host, pids) = host_with_tree(&fake, bench_config());
    let mut seen = Vec::new();
    let settle = Instant::now() + Duration::from_secs(6);
    while Instant::now() < settle {
        seen.extend(sup.poll());
        sup.wait(Duration::from_secs(1));
    }
    let window = Duration::from_secs(env("BENCH_WINDOW", 20));
    let (before, threads_before) = cpu();
    let began = Instant::now();
    let mut events = 0;
    let mut refreshes = 0;
    while began.elapsed() < window {
        sup.wait(Duration::from_secs(1));
        events += sup.poll().len();
        refreshes += 1;
    }
    let elapsed = began.elapsed().as_secs_f64();
    let (after, threads_after) = cpu();
    let pct = |ns: u64| (ns as f64 / 1e9 / elapsed * 100.0 * 1000.0).round() / 1000.0;
    let mut threads: Vec<Value> = threads_after
        .iter()
        .filter_map(|(tid, name, ns)| {
            let old = threads_before.iter().find(|t| t.0 == *tid)?.2;
            Some(json!({"tid": tid, "name": name, "cpu_pct": pct(ns - old)}))
        })
        .collect();
    threads.sort_by(|a, b| b["cpu_pct"].as_f64().partial_cmp(&a["cpu_pct"].as_f64()).unwrap());
    assert!(sup.is_ready(host));
    println!(
        "IDLE {}",
        json!({
            "os": std::env::consts::OS, "window_s": (elapsed * 10.0).round() / 10.0,
            "children": env("BENCH_CHILDREN", 4), "sleepers": env("BENCH_SLEEPERS", 0),
            "threads_per_sleeper": env("BENCH_THREADS", 30), "tree_processes": pids.len() + 1,
            "proven_idle": events == 0, "events_in_window": events, "refreshes": refreshes,
            "process_cpu_pct": pct(after - before), "threads": threads,
            "load_1m": std::fs::read_to_string("/proc/loadavg").ok().and_then(|l| l.split_whitespace().next().map(str::to_owned)),
        })
    );
}

/// Host death noticed (its exit to `Reaped`) and stop to zero processes (`stop_host` to
/// `Stopped`, and to every process of the tree gone), 10 rounds each.
#[test]
#[ignore]
fn tree_timings() {
    let mut notice = Vec::new();
    let mut left_at_reap = 0;
    let mut stop = Vec::new();
    for round in 0..20 {
        let fake = fake("good", &[]);
        let (mut sup, host, mut pids) = host_with_tree(&fake, config());
        pids.push(sup.host_pid(host).unwrap());
        let mut seen = Vec::new();
        let began = Instant::now();
        if round % 2 == 0 {
            sup.send(host, Command::Test(json!({"exit": 1})));
            until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
            notice.push(began.elapsed().as_secs_f64() * 1000.0);
            left_at_reap += pids.iter().filter(|p| running(**p)).count();
        } else {
            sup.stop_host(host);
            until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
                events.iter().any(|e| matches!(e, SupervisorEvent::Stopped { .. })).then_some(())
            });
            let stopped = began.elapsed().as_secs_f64() * 1000.0;
            let end = Instant::now() + Duration::from_secs(3);
            while pids.iter().any(|p| running(*p)) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.push((stopped, began.elapsed().as_secs_f64() * 1000.0));
        }
    }
    let stat = |mut v: Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let r = |x: f64| (x * 10.0).round() / 10.0;
        json!({"min": r(v[0]), "median": r(v[v.len() / 2]), "max": r(v[v.len() - 1]), "n": v.len()})
    };
    println!(
        "TIMINGS {}",
        json!({
            "os": std::env::consts::OS, "children": env("BENCH_CHILDREN", 4), "sleepers": env("BENCH_SLEEPERS", 0),
            "death_to_reaped_ms": stat(notice), "processes_running_at_reap": left_at_reap,
            "stop_to_stopped_ms": stat(stop.iter().map(|s| s.0).collect()),
            "stop_to_zero_ms": stat(stop.iter().map(|s| s.1).collect()),
        })
    );
}
