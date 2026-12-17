//! Review probes for M2.2 "watch each host's process tree without polling"
//! (native/m2/proc-watch at 2e8202761), kept as regression tests by fix round 1. Every `p`
//! probe failed at 2e8202761 (p8 on macOS only: on Linux with a cgroup it held); `c1` is a
//! check that held. The write-up is `docs/native/findings/m2-proc-watch-review.md`; the
//! round-1 notes on each probe say what changed.
//!
//! The quick ones run with the crate's tests (p1, p2, p3, p4, p10). The others are
//! `#[ignore]` (minutes, gigabytes, a fork storm or a stopped host for 20 s):
//!
//!   cargo test -p native-engine --test review -- --ignored --test-threads=1 --nocapture <name>
//!
//! Linux probes that need a cgroup run under
//! `systemd-run --user --scope -p Delegate=yes -p TasksMax=600 …` and say SKIPPED otherwise
//! (with `AXIO_REQUIRE_CGROUP=1`, a missing cgroup fails them instead).
//!
//! The hostile host is the author's fake host behind a three-line `sh` wrapper that first
//! starts `$AXIO_HOSTILE` as a child of the host (same uid, unsandboxed: what a compromised
//! WebKit network process or a Chromium browser process is), then execs the fake host. No
//! code of the crate is changed.

#[path = "../support/mod.rs"]
mod support;

mod recheck;
mod recheck2;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use native_engine::pin::Variant;
use native_engine::supervisor::write_pin;
use native_engine::{Command, HostId, Supervisor, SupervisorConfig, SupervisorEvent};
#[cfg(target_os = "linux")]
use native_engine::{Confine, TreePolicy};
use native_surface::restart::Start;
use serde_json::json;
use support::*;

struct Hostile {
    fake: Fake,
    out: PathBuf,
}

/// A pin whose executable runs `script` (sh) as a child of the host, then is the fake host.
/// `delay` (seconds, may be "0") is slept by the wrapper before it starts the script, so that
/// the script's shell is forked after the supervisor has begun to watch the host.
fn hostile(script: &str, delay: &str) -> Hostile {
    let dir = scratch("hostile");
    let root = dir.join("root");
    let out = dir.join("out");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&out).unwrap();
    fs::copy(FAKE, root.join("axio-fake-host")).unwrap();
    let wrapper = root.join("hostile-host");
    fs::write(
        &wrapper,
        "#!/bin/sh\n[ \"$AXIO_DELAY\" = 0 ] || /bin/sleep \"$AXIO_DELAY\"\n/bin/sh -c \"$AXIO_HOSTILE\" 3<&- </dev/null >/dev/null 2>>\"$AXIO_OUT/err\" &\nexec \"$AXIO_REAL\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let pin = dir.join("pin.json");
    let real = root.join("axio-fake-host");
    write_pin(
        &pin,
        "fake",
        Variant::Test,
        "fake-1",
        std::slice::from_ref(&root),
        (0, "hostile-host"),
        &["--scenario", "good", "--heartbeat-ms", "100"],
        &[
            ("AXIO_FAKE", "1"),
            ("AXIO_HOSTILE", script),
            ("AXIO_DELAY", delay),
            ("AXIO_OUT", out.to_str().unwrap()),
            ("AXIO_REAL", real.to_str().unwrap()),
        ],
        &default_profile_files(),
    )
    .unwrap();
    Hostile { fake: Fake { profile: dir.join("profile"), log: dir.join("host.log"), pin, dir }, out }
}

fn ready_host(fake: &Fake, config: SupervisorConfig) -> (Supervisor, HostId, Vec<SupervisorEvent>) {
    let mut sup = supervisor_with(fake, config);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    (sup, host, seen)
}

/// The pid a hostile script wrote to `out/<name>`, once it is there (the supervisor keeps
/// being polled meanwhile).
fn pid_file(sup: &mut Supervisor, seen: &mut Vec<SupervisorEvent>, out: &Path, name: &str, within: Duration) -> i32 {
    let end = Instant::now() + within;
    loop {
        if let Some(pid) = fs::read_to_string(out.join(name)).ok().and_then(|t| t.trim().parse::<i32>().ok()) {
            return pid;
        }
        assert!(
            Instant::now() < end,
            "the hostile script never wrote {name}; stderr: {}",
            fs::read_to_string(out.join("err")).unwrap_or_default()
        );
        seen.extend(sup.poll());
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn ended(events: &[SupervisorEvent]) -> Option<()> {
    events.iter().any(|e| matches!(e, SupervisorEvent::Reaped { .. } | SupervisorEvent::Stopped { .. })).then_some(())
}

/// What the reap said was left of the tree (`None`: zero processes).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn left(events: &[SupervisorEvent]) -> Option<String> {
    events.iter().find_map(|e| match e {
        SupervisorEvent::Reaped { left, .. } | SupervisorEvent::Stopped { left, .. } => Some(left.clone()),
        _ => None,
    })?
}

fn kill9(pid: i32) {
    let _ = std::process::Command::new("/bin/kill").args(["-9", &pid.to_string()]).status();
}

fn still_running_after(pid: i32, time: Duration) -> bool {
    let end = Instant::now() + time;
    while Instant::now() < end {
        if !running(pid) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    running(pid)
}

/// The processes of a probe's storm or hopper. Linux: those whose command line holds
/// `marker` (read from /proc: the storm may have used up the scope's task limit, so no
/// fork). macOS: `perl` processes at nice 17 or more (17 on top of the test's own nice, at
/// most 20), which the probes' scripts set first (macOS
/// often shows no arguments, and `(perl)` as the name, for a process forked by a parent that
/// is gone, so `pgrep -f` misses them).
fn marked(marker: &str) -> Vec<i32> {
    if cfg!(target_os = "linux") {
        return fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
            .filter(|pid| {
                fs::read(format!("/proc/{pid}/cmdline"))
                    .map(|c| String::from_utf8_lossy(&c).contains(marker))
                    .unwrap_or(false)
            })
            .filter(|pid| running(*pid))
            .collect();
    }
    let out = std::process::Command::new("/bin/ps").args(["-axo", "pid=,nice=,stat=,comm="]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let (pid, nice, stat, comm) = (f.next()?, f.next()?, f.next()?, f.next()?);
            (nice.parse::<i32>().is_ok_and(|n| n >= 17) && !stat.starts_with('Z') && comm.contains("perl"))
                .then(|| pid.parse().ok())?
        })
        .collect()
}

fn kill_marked(marker: &str) {
    for _ in 0..300 {
        let now = marked(marker);
        if now.is_empty() {
            return;
        }
        let mut kill = std::process::Command::new("/bin/kill");
        kill.arg("-9").args(now.iter().map(|p| p.to_string())).stderr(std::process::Stdio::null());
        let _ = kill.status();
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
fn has_cgroup(sup: &Supervisor, what: &str) -> bool {
    let boundary = sup.tree_boundary();
    if boundary.starts_with("cgroup") {
        return true;
    }
    assert!(std::env::var_os("AXIO_REQUIRE_CGROUP").is_none(), "{what}: no cgroup: {boundary}");
    println!("REVIEW {what}: SKIPPED, no cgroup: {boundary}");
    false
}

/// The shell's cgroup, from `tree_boundary()` (`cgroup <dir>, <confinement>`).
#[cfg(target_os = "linux")]
fn base_of(sup: &Supervisor) -> PathBuf {
    let boundary = sup.tree_boundary();
    PathBuf::from(boundary.strip_prefix("cgroup ").unwrap().split(", ").next().unwrap())
}

/// How the supervisor ends the host in a probe.
fn end_host(how: &str, sup: &mut Supervisor, host: HostId, seen: &mut Vec<SupervisorEvent>) {
    match how {
        "failed" => seen.extend(sup.fail_host(host, "test_kill", None)),
        "stopped" => sup.stop_host(host),
        "crashed" => {
            sup.send(host, Command::Test(json!({"exit": 1})));
        }
        other => panic!("{other}"),
    }
}

// ---------------------------------------------------------------------------------------
// P1 (T3; the commit's "Reaped and Stopped mean zero processes"). Linux, cgroup.
// A member of the host's cgroup takes the write bit off `cgroup.kill` (the file is the
// user's; kernfs honours chmod). `HostCgroup::kill` opens the file by path at kill time, gets
// EACCES, and the error is dropped (`let _ = cgroup.kill()`). The exit watcher then waits
// EMPTY_WAIT (1 s), "kills" again, reaps and reports Reaped while the cgroup is populated;
// `cgroup.remove()` fails silently and the directory stays. No migration is involved.
// Round 1: `cgroup.kill` is opened when the cgroup is made, so the chmod changes nothing
// (Landlock does not cover chmod either), and the reap waits for `populated 0`.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn p1_reaped_while_the_cgroup_is_populated_after_chmod_of_cgroup_kill() {
    let mut failures = Vec::new();
    for how in ["failed", "stopped", "crashed"] {
        let script = r#"own=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
chmod a-w "$own/cgroup.kill"
setsid /bin/sleep 300 &
echo $! > "$AXIO_OUT/orphan""#;
        let h = hostile(script, "0");
        let (mut sup, host, mut seen) = ready_host(&h.fake, config());
        if !has_cgroup(&sup, "p1") {
            return;
        }
        let cgroup = sup.host_cgroup(host).expect("a cgroup");
        let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(300));
        assert!(running(orphan));
        let began = Instant::now();
        end_host(how, &mut sup, host, &mut seen);
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let took = began.elapsed();
        let alive = running(orphan);
        let members = fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default().split_whitespace().count();
        let left = cgroup.exists();
        println!(
            "REVIEW p1 {how}: Reaped/Stopped after {took:?}; orphan running: {alive}; processes in the host's cgroup: {members}; cgroup directory left: {left}"
        );
        if alive || left || took > Duration::from_millis(900) {
            failures
                .push(format!("{how}: orphan running {alive}, {members} in cgroup, directory left {left}, {took:?}"));
        }
        // The probe's own cleanup.
        kill9(orphan);
        std::thread::sleep(Duration::from_millis(100));
        let _ = fs::remove_dir(&cgroup);
    }
    assert!(failures.is_empty(), "Reaped/Stopped with processes left: {failures:#?}");
}

// ---------------------------------------------------------------------------------------
// P12 (T3; the same claim, with no hostile process). Linux, cgroup.
// The exit watcher waits EMPTY_WAIT (1 s) for `populated 0` and then reaps anyway, and says
// nothing. A killed process is in its cgroup until the kernel has unmapped its memory: on
// lenovo 5.5 GB in one process take 0.92 s and 6.5 GB 1.13 s (`teardown.py`). A host with
// one helper that holds AXIO_GB (default 7) of touched memory is ended; at Reaped the
// host's cgroup is still populated. Round 1: the reap waits for `populated 0` (bounded by
// TREE_WAIT, 5 s, and then reported in `left`).
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn p12_reaped_while_a_big_helper_is_still_being_torn_down() {
    let left_of = left;
    let gb: f64 = std::env::var("AXIO_GB").ok().and_then(|n| n.parse().ok()).unwrap_or(7.0);
    let script = format!(
        r#"exec python3 -c 'import mmap, os, time
n = int({gb} * (1 << 30))
m = mmap.mmap(-1, n)
for o in range(0, n, 4096): m[o] = 1
open(os.environ["AXIO_OUT"] + "/orphan", "w").write(str(os.getpid()))
time.sleep(600)'"#
    );
    let h = hostile(&script, "0");
    let long = Duration::from_secs(120);
    let (mut sup, host, mut seen) =
        ready_host(&h.fake, SupervisorConfig { quiet_notice: long, quiet_kill: long, ..config() });
    if !has_cgroup(&sup, "p12") {
        return;
    }
    let cgroup = sup.host_cgroup(host).expect("a cgroup");
    let helper = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(90));
    let began = Instant::now();
    seen.extend(sup.fail_host(host, "test_kill", None));
    until(&mut sup, Duration::from_secs(8), &mut seen, ended);
    let took = began.elapsed();
    let alive = running(helper);
    let there = cgroup.exists();
    let events = fs::read_to_string(cgroup.join("cgroup.events")).unwrap_or_default().replace('\n', " ");
    let helper_cgroup = fs::read_to_string(format!("/proc/{helper}/cgroup")).unwrap_or_default().trim().to_owned();
    let helper_stat: String = fs::read_to_string(format!("/proc/{helper}/stat"))
        .unwrap_or_default()
        .split_whitespace()
        .take(4)
        .collect::<Vec<_>>()
        .join(" ");
    let gone_after = {
        let t = Instant::now();
        while running(helper) && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        t.elapsed()
    };
    std::thread::sleep(Duration::from_millis(50));
    let left = cgroup.exists();
    let _ = fs::remove_dir(&cgroup);
    println!(
        "REVIEW p12 ({gb} GB): Reaped after {took:?}; at Reaped: host cgroup exists: {there}, cgroup.events {events:?}, helper still a process: {alive} (stat {helper_stat:?}, cgroup {helper_cgroup:?}; gone {gone_after:?} later); cgroup directory left: {left}"
    );
    println!("REVIEW p12: left {:?}", left_of(&seen));
    assert!(!alive && !left, "Reaped with the helper still a process ({alive}) and the cgroup left ({left})");
}

// ---------------------------------------------------------------------------------------
// P2 (T3; the author's known-open item, measured). Linux, cgroup.
// A member writes its pid to another cgroup's `cgroup.procs`: (a) the shell's own cgroup,
// (b) a cgroup it makes itself one level above the shell's. In both it survived Reaped.
// Round 1: with Landlock (the default where the kernel has it) the move and the mkdir are
// refused, and the escapee ends with its host. With `Confine::Off` (an engine that needs
// bubblewrap) a move into the shell's cgroup is reported in the reap's `left`; a move
// elsewhere is not seen (the recorded gap: printed, not asserted).
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn p2_a_member_that_moves_to_another_cgroup_outlives_reaped() {
    let mut failures = Vec::new();
    let cases = [
        (Confine::Landlock, "shell", "failed"),
        (Confine::Landlock, "shell", "crashed"),
        (Confine::Landlock, "outside", "failed"),
        (Confine::Landlock, "outside", "stopped"),
        (Confine::Off, "shell", "failed"),
        (Confine::Off, "shell", "crashed"),
        (Confine::Off, "outside", "failed"),
    ];
    for (confine, to, how) in cases {
        let script = r#"own=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
base=${own%/*}
if [ "$AXIO_TO" = shell ]; then dest=$base; else dest=${base%/*}/axio-review-escape-$$; mkdir "$dest"; echo "mkdir=$?" > "$AXIO_OUT/mkdir"; fi
echo "$dest" > "$AXIO_OUT/dest"
setsid /bin/sh -c "echo \$\$ > $AXIO_OUT/orphan; echo \$\$ > $dest/cgroup.procs; echo moved=\$? > $AXIO_OUT/moved; exec /bin/sleep 300" &"#;
        let script = script.replace("$AXIO_TO", to);
        let h = hostile(&script, "0");
        let (mut sup, host, mut seen) = ready_host(&h.fake, SupervisorConfig { confine, ..config() });
        if !has_cgroup(&sup, "p2") {
            return;
        }
        let landlock = sup.tree_boundary().contains("landlock");
        if confine == Confine::Landlock && !landlock {
            println!("REVIEW p2: SKIPPED Landlock cases, {}", sup.tree_boundary());
            continue;
        }
        let cgroup = sup.host_cgroup(host).expect("a cgroup");
        let base = cgroup.parent().unwrap().to_path_buf();
        let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(5));
        let end = Instant::now() + Duration::from_secs(5);
        while !h.out.join("moved").exists() && Instant::now() < end {
            run_for(&mut sup, Duration::from_millis(10), &mut seen);
        }
        let dest = PathBuf::from(fs::read_to_string(h.out.join("dest")).unwrap().trim());
        let moved = fs::read_to_string(h.out.join("moved")).unwrap_or_default().trim().to_owned();
        std::thread::sleep(Duration::from_millis(300));
        let began = Instant::now();
        end_host(how, &mut sup, host, &mut seen);
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let took = began.elapsed();
        let alive = running(orphan);
        let in_shell = fs::read_to_string(base.join("cgroup.procs"))
            .unwrap_or_default()
            .split_whitespace()
            .any(|p| p == orphan.to_string());
        let said = left(&seen);
        println!(
            "REVIEW p2 {confine:?} to={to} {how}: {moved}; Reaped/Stopped after {took:?}; escapee running: {alive}; in the shell's cgroup.procs: {in_shell}; left: {said:?}"
        );
        let reported = said.as_deref().is_some_and(|l| l.contains(&orphan.to_string()));
        match (confine, to) {
            (Confine::Landlock, _) if alive || moved == "moved=0" => {
                failures.push(format!("{confine:?} to={to} {how}: {moved}, pid {orphan} alive {alive}"))
            }
            (Confine::Off, "shell") if alive && !reported => {
                failures.push(format!("{confine:?} to={to} {how}: pid {orphan} alive and not reported"))
            }
            _ => {}
        }
        kill9(orphan);
        std::thread::sleep(Duration::from_millis(100));
        if to == "outside" {
            let _ = fs::remove_dir(&dest);
        }
    }
    assert!(failures.is_empty(), "escaped by cgroup migration: {failures:#?}");
}

// ---------------------------------------------------------------------------------------
// P3 (T3; a regression of the M1 fix `m1-webkit-linux-recheck` item 6 on the fallback path).
// Linux without a cgroup (`TreePolicy::Remembered` here; in the product: glibc < 2.41, an
// ssh/session scope, a container). The host is quiet for more than BUSY_FOR (heartbeats
// only), then starts a helper in a session of its own, and 1.5 s later (three scan periods of
// native/main) it dies, or the supervisor ends it. Nothing scanned: the helper survives.
// Round 1: the host's environment carries a tree mark, and the end (also after a crash)
// searches every process of the user for it.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn p3_fallback_a_helper_started_after_five_quiet_seconds_outlives_its_host() {
    let mut failures = Vec::new();
    for how in ["crashed", "failed"] {
        // "crashed": the script itself kills the host, so no command makes the host busy.
        let script = r#"sleep 8
setsid /bin/sleep 300 &
echo $! > "$AXIO_OUT/orphan"
sleep 1.5
[ "$AXIO_HOW" = crashed ] && kill -9 $PPID"#
            .replace("$AXIO_HOW", how);
        let h = hostile(&script, "0");
        let (mut sup, host, mut seen) =
            ready_host(&h.fake, SupervisorConfig { tree: TreePolicy::Remembered, ..config() });
        let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(12));
        let scans_before = sup.host_tree_scans(host).unwrap();
        run_for(&mut sup, Duration::from_millis(1400), &mut seen);
        let scans_after = sup.host_tree_scans(host).unwrap();
        if how == "failed" {
            seen.extend(sup.fail_host(host, "test_kill", None));
        }
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let alive = still_running_after(orphan, Duration::from_secs(2));
        println!(
            "REVIEW p3 {how}: scans in the 1.4 s after the helper started: {}; helper running 2 s after Reaped: {alive}",
            scans_after - scans_before
        );
        if alive {
            failures.push(format!("{how}: helper {orphan} outlived its host"));
        }
        kill9(orphan);
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// ---------------------------------------------------------------------------------------
// P4 (hygiene; "inotify/cgroup leftovers over many host restarts"). Linux, cgroup.
// A member makes a cgroup inside the host's. After the end the supervisor's `remove()`
// (rmdir) failed with ENOTEMPTY, silently: one directory stayed per host start.
// Round 1: removal is bottom-up (unconfined host); with Landlock the mkdir is refused.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn p4_a_cgroup_made_inside_the_hosts_cgroup_leaks_it_on_every_restart() {
    let script = r#"own=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
mkdir "$own/sub"; echo "mkdir=$?" > "$AXIO_OUT/made"; echo 1 > "$AXIO_OUT/orphan""#;
    let mut left_dirs = Vec::new();
    let mut made = Vec::new();
    for (round, confine) in
        [Confine::Off, Confine::Off, Confine::Off, Confine::Landlock, Confine::Landlock].into_iter().enumerate()
    {
        let h = hostile(script, "0");
        let (mut sup, host, mut seen) = ready_host(&h.fake, SupervisorConfig { confine, ..config() });
        if !has_cgroup(&sup, "p4") {
            return;
        }
        let cgroup = sup.host_cgroup(host).expect("a cgroup");
        pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(5));
        let mkdir = fs::read_to_string(h.out.join("made")).unwrap_or_default().trim().to_owned();
        made.push(format!("{round} {confine:?} {mkdir} ({})", sup.tree_boundary()));
        seen.extend(sup.fail_host(host, "test_kill", None));
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        if cgroup.exists() {
            left_dirs.push(cgroup);
        }
        if confine == Confine::Landlock && sup.tree_boundary().contains("landlock") {
            assert_ne!(mkdir, "mkdir=0", "Landlock let the host make a cgroup");
        }
    }
    println!("REVIEW p4: host cgroups left after 5 host ends: {}; {made:?}", left_dirs.len());
    let n = left_dirs.len();
    for dir in left_dirs {
        let _ = fs::remove_dir(dir.join("sub"));
        let _ = fs::remove_dir(&dir);
    }
    assert_eq!(n, 0, "host cgroups left behind");
}

// ---------------------------------------------------------------------------------------
// P10 (T3; "is the fallback used silently"). Linux, cgroup.
// When a host's cgroup cannot be made at its start (here: the name is taken, as after a
// crashed shell whose pid this shell got again; also EMFILE, `cgroup.max.descendants`, a
// cgroup made read-only meanwhile), the default policy starts the host without one and
// says nothing: no event, and `tree_boundary()` still answers `cgroup …`.
// Round 1: a taken name is skipped, and a host that gets no cgroup says so in its `Ready`
// (`tree`) and in `host_tree()`.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn p10_a_host_whose_cgroup_cannot_be_made_starts_without_one_silently() {
    let fake = fake("good", &[]);
    let mut sup = supervisor_with(&fake, config());
    if !has_cgroup(&sup, "p10") {
        return;
    }
    let base = base_of(&sup);
    // The names the next hosts would get: this shell's token and the next numbers (the
    // counter is process-wide), read from a first host's cgroup.
    let first = sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    let name = sup.host_cgroup(first).unwrap().file_name().unwrap().to_string_lossy().into_owned();
    seen.extend(sup.fail_host(first, "test_kill", None));
    until(&mut sup, Duration::from_secs(8), &mut seen, ended);
    let (stem, n) = name.rsplit_once('-').unwrap();
    let n: u64 = n.parse().unwrap();
    let taken: Vec<PathBuf> = (n + 1..n + 65).map(|k| base.join(format!("{stem}-{k}"))).collect();
    let made: Vec<&PathBuf> = taken.iter().filter(|d| fs::create_dir(d).is_ok()).collect();
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    let cgroup = sup.host_cgroup(host);
    let said = sup.host_tree(host).unwrap();
    let events = summary(&seen);
    seen.extend(sup.fail_host(host, "test_kill", None));
    until(&mut sup, Duration::from_secs(8), &mut seen, ended);
    for dir in made {
        let _ = fs::remove_dir(dir);
    }
    println!("REVIEW p10: host cgroup: {cgroup:?}; host_tree(): {said}; events: {events:?}");
    assert!(cgroup.is_some(), "the host runs without a cgroup ({said:?})");
    assert!(said.starts_with(&format!("cgroup {}", cgroup.unwrap().display())), "{said}");
}

// ---------------------------------------------------------------------------------------
// P11 (hygiene; "cgroup directories left behind after crashes of the shell itself").
// Linux, cgroup. A shell (a child of this test: the same test binary with AXIO_ROLE=shell)
// starts a host and is SIGKILLed. Counted one second later: host cgroups of the dead shell
// that are still there, and the processes in them. Nothing swept them, now or at the next
// start. Round 1: the next shell's start (`Cgroups::detect`) kills and removes them; the
// probe starts a supervisor one second after the kill and checks.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn p11_a_killed_shell_leaves_its_hosts_cgroups_and_what_is_in_them() {
    if let Ok(note) = std::env::var("AXIO_SHELL_NOTE") {
        // The shell: one host with a helper in a session of its own, then idle.
        let h = hostile("setsid /bin/sleep 300 &\necho $! > \"$AXIO_OUT/orphan\"", "0");
        let (mut sup, host, mut seen) = ready_host(&h.fake, config());
        if !sup.tree_boundary().starts_with("cgroup") {
            fs::write(&note, "none").unwrap();
            return;
        }
        pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(5));
        fs::write(&note, sup.host_cgroup(host).unwrap().to_str().unwrap()).unwrap();
        run_for(&mut sup, Duration::from_secs(30), &mut seen);
        return;
    }
    let note = scratch("p11").join("note");
    let mut shell = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["p11_", "--ignored", "--test-threads=1"])
        .env("AXIO_SHELL_NOTE", &note)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !note.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    let text = fs::read_to_string(&note).unwrap_or_default();
    kill9(shell.id() as i32);
    let _ = shell.wait();
    if text == "none" || text.is_empty() {
        println!("REVIEW p11: SKIPPED, no cgroup ({text:?})");
        return;
    }
    let cgroup = PathBuf::from(text);
    std::thread::sleep(Duration::from_secs(1));
    let before: Vec<i32> = fs::read_to_string(cgroup.join("cgroup.procs"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    let next = supervisor_with(&fake("good", &[]), config());
    let left = cgroup.exists();
    let alive: Vec<i32> = before.iter().copied().filter(|p| running(*p)).collect();
    println!(
        "REVIEW p11: 1 s after the shell was killed: {} processes in its host cgroup; after the next start: cgroup still there: {left}, of those still running: {alive:?}; swept: {:?}",
        before.len(),
        next.swept()
    );
    let _ = fs::write(cgroup.join("cgroup.kill"), "1");
    std::thread::sleep(Duration::from_millis(200));
    let _ = fs::remove_dir(&cgroup);
    assert!(!left && alive.is_empty(), "the dead shell's host cgroup is left with {alive:?}");
}

// ---------------------------------------------------------------------------------------
// P5 (I1 "the shell never hangs on a host"; T3 "stop to zero"). Both platforms.
// `HostProcess::kill` runs on the caller's thread (the shell's) and, before anything else,
// stops the host and walks its whole tree (`tree::kill_all`, at least two rounds with a 1 ms
// sleep, every thread's `children` file on Linux), holding the process lock. With a cgroup
// the walk buys nothing (`cgroup.kill` follows). The time `fail_host` blocks its caller is
// measured for a host with 8 helpers of 400 threads (a Gecko-sized tree on Linux) and, on
// macOS, 300 helper processes.
// ---------------------------------------------------------------------------------------
#[test]
#[ignore]
fn p5_ending_a_host_blocks_the_callers_thread_for_a_walk_of_its_tree() {
    let mut worst = Duration::ZERO;
    let mut rows = Vec::new();
    for round in 0..5 {
        let script = if cfg!(target_os = "macos") {
            "i=0; while [ $i -lt 300 ]; do /bin/sleep 300 & i=$((i+1)); done; echo 1 > \"$AXIO_OUT/orphan\"; wait"
        } else {
            "echo 1 > \"$AXIO_OUT/orphan\""
        };
        let h = hostile(script, "0.2");
        let (mut sup, host, mut seen) = ready_host(&h.fake, config());
        pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(20));
        if cfg!(target_os = "linux") {
            for _ in 0..8 {
                sup.send(host, Command::Test(json!({"spawn_sleeper": 400})));
            }
        }
        run_for(&mut sup, Duration::from_millis(1500), &mut seen);
        let began = Instant::now();
        seen.extend(sup.fail_host(host, "test_kill", None));
        let blocked = began.elapsed();
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let total = began.elapsed();
        rows.push(format!("round {round}: fail_host blocked {blocked:?}, zero after {total:?}"));
        worst = worst.max(blocked);
    }
    println!("REVIEW p5 ({}): {rows:#?}", std::env::consts::OS);
    // One 60 Hz frame; the shell's thread is the UI thread.
    assert!(worst < Duration::from_millis(16), "fail_host blocked the caller for {worst:?}");
}

// ---------------------------------------------------------------------------------------
// P6 (T3). macOS. A helper that daemonizes (fork, the parent `_exit`s at once, the child
// takes a session of its own) is a child of launchd, in no group and no tree of the host. It
// is reached only if the kqueue thread listed it under its parent before the parent was
// gone: a race the helper's side can load. Two cases, AXIO_ROUNDS rounds each (default 10),
// for a host the supervisor ends and one that dies on its own:
//   quiet: nothing else happens in the tree.
//   noise: a sibling with 150 idle children forks and reaps in a loop, so every event costs
//          the kqueue thread a walk of 150 processes (`tree::descendants(parent)`).
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn p6_macos_a_daemonized_helper_outlives_its_host() {
    let rounds: usize = std::env::var("AXIO_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(10);
    let mut report = Vec::new();
    let mut escaped_total = 0;
    for noise in [false, true] {
        for how in ["failed", "stopped", "crashed"] {
            let mut escaped = 0;
            for _ in 0..rounds {
                // The wrapper sleeps 0.3 s first, so the script's shell is forked long after
                // the supervisor began to watch the host.
                let noise_line = if noise {
                    r#"/usr/bin/perl -e 'use POSIX; use Time::HiRes qw(time); my $end = time + 6; for (1..150) { my $p = fork(); if (defined $p && $p == 0) { sleep 8; POSIX::_exit(0) } } while (time < $end) { my $p = fork(); if (defined $p && $p == 0) { POSIX::_exit(0) } waitpid($p, 0) if $p; }' &
sleep 0.5
"#
                } else {
                    ""
                };
                let script = format!(
                    r#"sleep 0.5
{noise_line}/usr/bin/perl -e 'use POSIX; my $p = fork(); POSIX::_exit(0) if $p; POSIX::setsid(); open(F, ">", "$ENV{{AXIO_OUT}}/orphan"); print F $$; close F; exec "/bin/sleep", "300";'"#
                );
                let h = hostile(&script, "0.3");
                let (mut sup, host, mut seen) = ready_host(&h.fake, config());
                let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(8));
                run_for(&mut sup, Duration::from_millis(300), &mut seen);
                end_host(how, &mut sup, host, &mut seen);
                until(&mut sup, Duration::from_secs(8), &mut seen, ended);
                if still_running_after(orphan, Duration::from_millis(500)) {
                    escaped += 1;
                }
                kill9(orphan);
            }
            let case = if noise { "noise" } else { "quiet" };
            report
                .push(format!("{case} {how}: {escaped}/{rounds} daemonized helpers alive 0.5 s after Reaped/Stopped"));
            escaped_total += escaped;
        }
    }
    println!("REVIEW p6: {report:#?}");
    assert_eq!(escaped_total, 0, "{report:#?}");
}

// ---------------------------------------------------------------------------------------
// P8 (T3). A bounded fork storm racing the end of the host: every process forks every 3 ms,
// each child takes a session of its own, and one process in five exits after its fork (so
// the storm keeps turning over below its limit: children of dead parents). Bounded by RLIMIT_NPROC (macOS: the user's
// count + 120) or the scope's TasksMax (Linux), and by a deadline after which every process
// of the storm exits by itself (AXIO_STORM_S, default 12 s). Counted: processes of the storm
// alive when Reaped is reported.
//   macOS: pause-and-walk plus the kqueue memory. Linux with a cgroup: `cgroup.kill`.
// ---------------------------------------------------------------------------------------
#[test]
#[ignore]
fn p8_a_fork_storm_racing_the_end_of_the_host() {
    let rounds: usize = std::env::var("AXIO_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(3);
    let life: u64 = std::env::var("AXIO_STORM_S").ok().and_then(|n| n.parse().ok()).unwrap_or(12);
    let mut report = Vec::new();
    let mut escaped_total = 0;
    for how in ["failed", "crashed"] {
        for round in 0..rounds {
            let marker = format!("axio-storm-{}-{how}-{round}", std::process::id());
            let limit =
                if cfg!(target_os = "macos") { "ulimit -u $(( $(ps -U $(id -u) | wc -l) + 120 ))\n" } else { "" };
            let script = format!(
                r#"{limit}end=$(( $(date +%s) + {life} ))
exec /usr/bin/perl -e 'use POSIX; use Time::HiRes qw(time usleep); my $end = shift; setpriority(0, 0, 17); while (time < $end) {{ my $p = fork(); if (defined $p && $p == 0) {{ POSIX::setsid(); srand(); }} usleep(3000); POSIX::_exit(0) if rand() < 0.2; }}' $end {marker}"#
            );
            let h = hostile(&script, "0.3");
            let (mut sup, host, mut seen) = ready_host(&h.fake, config());
            run_for(&mut sup, Duration::from_millis(1500), &mut seen);
            let before = marked(&marker).len();
            assert!(before > 0, "no storm; the script's stderr: {:?}", fs::read_to_string(h.out.join("err")));
            let began = Instant::now();
            end_host(how, &mut sup, host, &mut seen);
            let blocked = began.elapsed();
            until(&mut sup, Duration::from_secs(8), &mut seen, ended);
            let took = began.elapsed();
            let at_reap = marked(&marker).len();
            std::thread::sleep(Duration::from_millis(500));
            let later = marked(&marker).len();
            report.push(format!(
                "{how} {round} ({}): storm {before} processes; end call blocked {blocked:?}; Reaped after {took:?}; storm processes at Reaped: {at_reap}, 0.5 s later: {later}",
                sup.tree_boundary()
            ));
            escaped_total += later;
            kill_marked(&marker);
        }
    }
    println!("REVIEW p8: {report:#?}");
    assert_eq!(escaped_total, 0, "{report:#?}");
}

// ---------------------------------------------------------------------------------------
// P9 (T5 on macOS; I1). macOS. A host that is stopped (SIGSTOP from any process of the
// user, or from its own helper) makes `wait_exit_keep` spin: `waitid(WEXITED | WNOWAIT)`
// returns the stop at once, every time, and the loop sleeps 1 ms between calls. The exit
// supervisor's CPU time is read from `ps` over 20 s with the watchdog set far away.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn p9_macos_a_stopped_host_makes_the_exit_watcher_poll() {
    let cpu = || {
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "utime=,stime=", "-p", &std::process::id().to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let secs = |text: &str| -> f64 {
        text.split_whitespace()
            .map(|t| {
                let (m, s) = t.split_once(':').unwrap_or(("0", t));
                m.parse::<f64>().unwrap_or(0.0) * 60.0 + s.parse::<f64>().unwrap_or(0.0)
            })
            .sum()
    };
    let h = hostile("sleep 1; kill -STOP $PPID; echo 1 > \"$AXIO_OUT/orphan\"", "0");
    let long = Duration::from_secs(60);
    let (mut sup, host, mut seen) =
        ready_host(&h.fake, SupervisorConfig { quiet_notice: long, quiet_kill: long, ..config() });
    pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(5));
    // Sleep without polling the supervisor: only its own threads run.
    let before = secs(&cpu());
    std::thread::sleep(Duration::from_secs(20));
    let stopped = secs(&cpu()) - before;
    seen.extend(sup.fail_host(host, "test_kill", None));
    until(&mut sup, Duration::from_secs(8), &mut seen, ended);
    println!(
        "REVIEW p9: supervisor process CPU over 20 s with a stopped host: {stopped:.2} s ({:.2} %)",
        stopped * 5.0
    );
    assert!(stopped < 0.02, "the exit watcher polls a stopped host: {stopped:.2} s CPU in 20 s (T5: 0.3 %)");
}

// ---------------------------------------------------------------------------------------
// C1 (a check that holds, not a finding). Linux, cgroup. 100 hosts started and ended (half
// killed, half crashed): the supervisor's open descriptors and threads do not grow and no
// host cgroup is left.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn c1_no_descriptor_thread_or_cgroup_is_left_over_100_restarts() {
    let count = |dir: &str| fs::read_dir(dir).unwrap().count();
    let fake = fake("good", &[]);
    let mut base = None;
    let mut before = (0, 0);
    for round in 0..101 {
        let (mut sup, host, mut seen) = ready_host(&fake, config());
        if !has_cgroup(&sup, "c1") {
            return;
        }
        base = Some(base_of(&sup));
        end_host(if round % 2 == 0 { "failed" } else { "crashed" }, &mut sup, host, &mut seen);
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        drop(sup);
        if round == 0 {
            std::thread::sleep(Duration::from_millis(200));
            before = (count("/proc/self/fd"), count("/proc/self/task"));
        }
    }
    std::thread::sleep(Duration::from_millis(500));
    let after = (count("/proc/self/fd"), count("/proc/self/task"));
    let left = fs::read_dir(base.unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("axio-host-"))
        .count();
    println!(
        "REVIEW c1: descriptors and threads after 1 restart {before:?}, after 101 {after:?}; host cgroups left: {left}"
    );
    assert!(after.0 <= before.0 + 2 && after.1 <= before.1 + 2 && left == 0);
}
