//! The host's process tree: hostile helpers end with their host, and an idle host is never
//! scanned. The numbers (death noticed, stop to zero, idle CPU) are in `tree_bench.rs`.
//!
//! Linux with a cgroup the user may write (a desktop session, or `systemd-run --user
//! --scope`): every test runs on the cgroup. Without one, the cgroup tests say so and pass,
//! unless `AXIO_REQUIRE_CGROUP=1`, which makes them fail.

#![cfg(target_os = "linux")]

mod support;

use std::time::{Duration, Instant};

use native_engine::{Command, HostId, Supervisor, SupervisorConfig, SupervisorEvent, TreePolicy};
use native_surface::restart::Start;
use serde_json::{json, Value};
use support::*;

fn ready_host(fake: &Fake, config: SupervisorConfig) -> (Supervisor, HostId, Vec<SupervisorEvent>) {
    let mut sup = supervisor_with(fake, config);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    (sup, host, seen)
}

/// The value of `key` in the host's log, once it is there.
fn logged(fake: &Fake, key: &str) -> Value {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = log_lines(fake).iter().find_map(|l| l.get(key).cloned()) {
            return value;
        }
        assert!(Instant::now() < end, "the host never logged {key}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_gone(pid: i32, within: Duration) -> bool {
    let end = Instant::now() + within;
    while running(pid) {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

fn cgroup_or_skip(sup: &Supervisor, what: &str) -> bool {
    let boundary = sup.tree_boundary();
    if boundary.starts_with("cgroup") {
        return true;
    }
    assert!(std::env::var_os("AXIO_REQUIRE_CGROUP").is_none(), "{what}: no cgroup: {boundary}");
    eprintln!("SKIPPED {what}: {boundary}");
    false
}

/// Processes whose environment holds `AXIO_HOPPER=<marker>` (Linux).
fn hoppers(marker: &str) -> Vec<i32> {
    let needle = format!("AXIO_HOPPER={marker}");
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/environ"))
                .map(|env| env.split(|b| *b == 0).any(|var| var == needle.as_bytes()))
                .unwrap_or(false)
        })
        .filter(|pid| running(*pid))
        .collect()
}

/// Linux: orphans in sessions of their own (a double fork: the fake host is no subreaper,
/// so they go to init at once), one that kills its own host, and one that changes its pid
/// every 50 ms all end with their host: when the supervisor ends it (stop, failure) and
/// when it dies on its own. Before the cgroup the double-fork orphan of a host that is not
/// a subreaper, the host killer and the pid changer all survived (`m1-webkit-linux-recheck`
/// item 6).
#[test]
fn orphans_in_their_own_sessions_end_with_the_host() {
    for how in ["failed", "stopped", "crashed", "killed_by_its_child"] {
        let fake = fake("good", &[]);
        let (mut sup, host, mut seen) = ready_host(&fake, config());
        if !cgroup_or_skip(&sup, "orphans") {
            return;
        }
        let cgroup = sup.host_cgroup(host).expect("a cgroup");
        let pid = sup.host_pid(host).unwrap();
        let marker = format!("hop-{}-{how}", std::process::id());
        sup.send(host, Command::Test(json!({"spawn_orphan": true})));
        sup.send(host, Command::Test(json!({"spawn_hopper": marker})));
        let orphan = logged(&fake, "orphan").as_i64().unwrap() as i32;
        assert!(orphan > 0 && running(orphan));
        // The orphan left the tree: its parent is no longer the host.
        std::thread::sleep(Duration::from_millis(200));
        let parent = std::fs::read_to_string(format!("/proc/{orphan}/stat")).unwrap();
        let parent: i32 = parent.rsplit_once(')').unwrap().1.split_whitespace().nth(1).unwrap().parse().unwrap();
        assert_ne!(parent, pid, "the orphan is still the host's child");
        // The hopper has said it started; under load its first generation may take a while.
        logged(&fake, "hopper");
        let deadline = Instant::now() + Duration::from_secs(5);
        while hoppers(&marker).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!hoppers(&marker).is_empty(), "no hopper");
        match how {
            "failed" => seen.extend(sup.fail_host(host, "test_kill", None)),
            "stopped" => sup.stop_host(host),
            "crashed" => {
                sup.send(host, Command::Test(json!({"exit": 1})));
            }
            _ => {
                sup.send(host, Command::Test(json!({"spawn_host_killer": 100})));
            }
        }
        let began = Instant::now();
        until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
            events
                .iter()
                .any(|e| matches!(e, SupervisorEvent::Reaped { .. } | SupervisorEvent::Stopped { .. }))
                .then_some(())
        });
        let took = began.elapsed();
        // Reaped means empty: nothing is left at that moment, not "soon".
        assert!(!running(orphan), "{how}: the orphan outlived its host");
        assert!(hoppers(&marker).is_empty(), "{how}: the pid changer outlived its host");
        if how == "killed_by_its_child" {
            let killer = logged(&fake, "killer").as_i64().unwrap() as i32;
            assert!(!running(killer), "{how}: the host's killer outlived it");
        }
        assert!(!cgroup.exists(), "{how}: the host's cgroup was not removed");
        eprintln!("{how}: reaped with nothing left after {took:?}");
    }
}

/// Linux: a host that cannot get a cgroup does not start when the policy requires one.
#[test]
fn a_required_cgroup_that_cannot_be_made_refuses_the_start() {
    let fake = fake("good", &[]);
    let sup = supervisor_with(&fake, SupervisorConfig { tree: TreePolicy::RequireCgroup, ..config() });
    if sup.tree_boundary().starts_with("cgroup") {
        // Here it can be made: the host starts in one.
        let (sup, host, _) = ready_host(&fake, SupervisorConfig { tree: TreePolicy::RequireCgroup, ..config() });
        assert!(sup.host_cgroup(host).is_some());
        return;
    }
    let mut sup = sup;
    match sup.ensure_host(&slot(), Start::User) {
        Err(native_engine::Refusal::Spawn(why)) => assert!(why.contains("tree_untracked"), "{why}"),
        other => panic!("started without a cgroup: {other:?}"),
    }
}

/// An idle host's tree is never scanned: with a cgroup never at all, without one (Linux)
/// only while the host is busy (a command or an event in the last 5 s), and never because
/// of heartbeats.
#[test]
fn an_idle_host_is_not_scanned() {
    for policy in [TreePolicy::Cgroup, TreePolicy::Remembered] {
        let fake = fake("good", &[]);
        let (mut sup, host, mut seen) = ready_host(&fake, SupervisorConfig { tree: policy, ..config() });
        let cgroup = sup.host_cgroup(host).is_some();
        sup.send(host, Command::Test(json!({"spawn_child": true})));
        run_for(&mut sup, Duration::from_millis(1200), &mut seen);
        let busy = sup.host_tree_scans(host).unwrap();
        if cgroup {
            assert_eq!(busy, 0, "{policy:?}: scanned with a cgroup");
        } else {
            assert!(busy >= 2, "{policy:?}: not scanned while busy ({busy})");
        }
        // Heartbeats every 100 ms, nothing else: idle after the busy window.
        run_for(&mut sup, native_engine::process::BUSY_FOR, &mut seen);
        let before = sup.host_tree_scans(host).unwrap();
        run_for(&mut sup, Duration::from_millis(2000), &mut seen);
        let after = sup.host_tree_scans(host).unwrap();
        assert_eq!(before, after, "{policy:?}: scanned while idle");
        eprintln!("{policy:?} ({}): {busy} scans while busy, {} while idle 2 s", sup.tree_boundary(), after - before);
    }
}

/// Linux without a cgroup: the busy-only scan keeps the old guarantee for a helper in a
/// session of its own (it is remembered while the host is busy).
#[test]
fn without_a_cgroup_a_remembered_helper_still_ends_with_a_crashed_host() {
    let fake = fake("good", &[]);
    let (mut sup, host, mut seen) = ready_host(&fake, SupervisorConfig { tree: TreePolicy::Remembered, ..config() });
    sup.send(host, Command::Test(json!({"spawn_escapee": true})));
    let escapee = logged(&fake, "escapee").as_i64().unwrap() as i32;
    std::thread::sleep(Duration::from_millis(800));
    sup.send(host, Command::Test(json!({"exit": 1})));
    until(&mut sup, Duration::from_secs(5), &mut seen, reaped);
    assert!(wait_gone(escapee, Duration::from_secs(2)), "the remembered helper outlived its host");
}
