//! Recheck 2 probes for fix round 2 of M2.2 (native/m2/proc-watch at 674c6c083: the
//! launcher, the sweep's lock files, the subreaper fallback). The write-up is
//! `docs/native/findings/m2-proc-watch-recheck2.md`. All are `#[ignore]`:
//!
//!   cargo test -p native-engine --test review -- --ignored --test-threads=1 --nocapture <name>_
//!
//! Each fails at 674c6c083 where its conditions are met and says SKIPPED otherwise.
//! `AXIO_CONFINE=namespaces` runs the hosts as a product shell does (`RequireCgroup`,
//! `Confine::Namespaces`: behind `axio-host-launch --namespaces`). The scripts next to this
//! file (`launch-attack.sh`, `launch-inner.sh`, `aa-probe.sh`, `wpe-r2.sh`) are the probes of
//! the launcher itself. No code of the crate is changed.
//!
//! s1 and s2 write in the shells' lock directory: run them with `XDG_RUNTIME_DIR` set to a
//! directory of the probe's own on a machine that other shells use.

#[cfg(target_os = "linux")]
use super::*;

/// The hosts' policy in these probes: the product's, or the tests' default.
#[cfg(target_os = "linux")]
fn chosen() -> SupervisorConfig {
    match std::env::var("AXIO_CONFINE").as_deref() {
        Ok("namespaces") => {
            SupervisorConfig { tree: TreePolicy::RequireCgroup, confine: Confine::Namespaces, ..config() }
        }
        _ => config(),
    }
}

/// (Round 3: the scripts below count only lock files that exist: a literal glob is not one,
/// and `:` with a failed redirection would end `sh`.)
/// Where shells keep their lock files. Round 3: `cgroup::lock_dir` itself (it now prefers
/// `/run/user/UID/axio-native`, which the launcher covers), so the host attacks the real place.
#[cfg(target_os = "linux")]
fn lock_dir() -> PathBuf {
    native_engine::cgroup::lock_dir().unwrap()
}

/// Kills what is in a host cgroup the probe left and removes it (the probe's own cleanup).
#[cfg(target_os = "linux")]
fn clear_cgroup(dir: &Path) {
    let _ = fs::write(dir.join("cgroup.kill"), "1");
    for _ in 0..100 {
        if fs::remove_dir(dir).is_ok() || !dir.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------------------
// S1 (the sweep's identity, r1 of the recheck). Linux, cgroup.
// A shell proves it is alive by an flock on `<lock dir>/shell-<token>.lock`; a sweep kills
// the cgroups of every token whose lock file it can lock. The lock directory is the user's
// (`$XDG_RUNTIME_DIR/axio-native`, else `<temp>/axio-native-<uid>`) and every host can write
// it: Landlock allows writes outside cgroupfs, and the launcher's mount namespace hides only
// `bus` and `systemd` of the runtime directory. A member of one host removes the lock files
// and makes new, empty ones in their place. The live shells still hold their locks, on files
// that no longer have a name. The next shell that starts locks the new files and kills the
// hosts of every live shell in its cgroup.
// Here: shell A is a child process with two supervisors (two tokens): one runs a good host,
// the other the hostile one. Shell B (this process) then starts in the same cgroup.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn s1_a_host_replaces_the_lock_files_and_the_next_shell_kills_a_live_shells_hosts() {
    if let Ok(note) = std::env::var("AXIO_S1_NOTE") {
        let good = fake("good", &[]);
        let (mut sup_good, host_good, mut seen_good) = ready_host(&good, chosen());
        let Some(cgroup) = sup_good.host_cgroup(host_good) else {
            fs::write(&note, format!("none {}", sup_good.tree_boundary())).unwrap();
            return;
        };
        let locks = lock_dir();
        let script = format!(
            r#"d={}
ls "$d" > "$AXIO_OUT/locks-seen" 2>&1
n=0; for f in "$d"/shell-*.lock; do [ -e "$f" ] || continue; rm -f "$f" && true > "$f" && n=$((n+1)); done
echo "$n" > "$AXIO_OUT/replaced""#,
            locks.display()
        );
        let h = hostile(&script, "0");
        let (mut sup_bad, host_bad, mut seen_bad) = ready_host(&h.fake, chosen());
        let replaced = pid_file(&mut sup_bad, &mut seen_bad, &h.out, "replaced", Duration::from_secs(8));
        let tree = sup_bad.host_tree(host_bad).unwrap();
        fs::write(&note, format!("{}\n{replaced}\n{tree}\n{}", cgroup.display(), std::process::id())).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            seen_good.extend(sup_good.poll());
            seen_bad.extend(sup_bad.poll());
            if ended(&seen_good).is_some() {
                break;
            }
            sup_good.wait(Duration::from_millis(5));
        }
        let events: Vec<String> = summary(&seen_good).into_iter().filter(|e| !e.starts_with("event ")).collect();
        fs::write(format!("{note}.events"), format!("{events:?}")).unwrap();
        std::thread::sleep(Duration::from_secs(20));
        return;
    }
    let probe = supervisor_with(&fake("good", &[]), chosen());
    if !has_cgroup(&probe, "s1") {
        return;
    }
    drop(probe);
    let dir = scratch("s1");
    let note = dir.join("note");
    let err = fs::File::create(dir.join("err")).unwrap();
    let mut shell = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["s1_", "--ignored", "--test-threads=1", "--nocapture"])
        .env("AXIO_S1_NOTE", &note)
        .stdout(std::process::Stdio::null())
        .stderr(err)
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(15);
    while !note.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    let text = fs::read_to_string(&note).unwrap_or_default();
    if text.is_empty() || text.starts_with("none") {
        println!(
            "REVIEW s1: SKIPPED ({text:?}; {:?})",
            fs::read_to_string(dir.join("err")).unwrap_or_default().lines().last()
        );
        kill9(shell.id() as i32);
        let _ = shell.wait();
        return;
    }
    let mut lines = text.lines();
    let cgroup = PathBuf::from(lines.next().unwrap());
    let (replaced, tree) = (lines.next().unwrap().to_owned(), lines.next().unwrap().to_owned());
    let before = recheck_pids(&cgroup);
    let alive_before = shell.try_wait().unwrap().is_none();
    // Shell B starts in the same cgroup: its start sweeps.
    let next = supervisor_with(&fake("good", &[]), chosen());
    let swept = next.swept().to_vec();
    std::thread::sleep(Duration::from_millis(1500));
    let still_there = cgroup.exists();
    let after: Vec<i32> = before.iter().copied().filter(|p| running(*p)).collect();
    let alive = shell.try_wait().unwrap().is_none();
    let events = fs::read_to_string(format!("{}.events", note.display())).unwrap_or_default();
    println!(
        "REVIEW s1: shell A (alive before {alive_before}, after {alive}); its hostile host ({tree}) replaced {replaced} lock files in {}; A's good host cgroup {} had {} processes; shell B's start swept {swept:?}; that cgroup still there: {still_there}, its processes running: {}; what A's other supervisor saw: {events}",
        lock_dir().display(),
        cgroup.file_name().unwrap().to_string_lossy(),
        before.len(),
        after.len(),
    );
    kill9(shell.id() as i32);
    let _ = shell.wait();
    std::thread::sleep(Duration::from_millis(300));
    drop(next);
    let cleanup = supervisor_with(&fake("good", &[]), chosen());
    drop(cleanup);
    assert!(
        alive && still_there && after.len() == before.len(),
        "a live shell's host was killed by another shell's start: swept {swept:?}"
    );
}

#[cfg(target_os = "linux")]
fn recheck_pids(cgroup: &Path) -> Vec<i32> {
    fs::read_to_string(cgroup.join("cgroup.procs"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}

// ---------------------------------------------------------------------------------------
// S2 (the sweep, p11 of the first review). Linux, cgroup.
// The same reach, the other way round: a member removes its own shell's lock file. When the
// shell is then killed, the next shell finds the dead shell's cgroups, finds no lock file,
// and leaves them alone ("its shell's lock is not here"): the dead shell's hosts live on,
// at every later start too.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn s2_a_host_removes_its_shells_lock_file_and_is_never_swept() {
    if let Ok(note) = std::env::var("AXIO_S2_NOTE") {
        let locks = lock_dir();
        let script = format!(
            r#"d={}
n=0; for f in "$d"/shell-*.lock; do [ -e "$f" ] || continue; rm -f "$f" && n=$((n+1)); done
echo "$n" > "$AXIO_OUT/removed"
setsid /bin/sleep 300 &"#,
            locks.display()
        );
        let h = hostile(&script, "0");
        let (mut sup, host, mut seen) = ready_host(&h.fake, chosen());
        let Some(cgroup) = sup.host_cgroup(host) else {
            fs::write(&note, format!("none {}", sup.tree_boundary())).unwrap();
            return;
        };
        let removed = pid_file(&mut sup, &mut seen, &h.out, "removed", Duration::from_secs(8));
        run_for(&mut sup, Duration::from_millis(300), &mut seen);
        fs::write(&note, format!("{}\n{removed}\n{}", cgroup.display(), sup.host_tree(host).unwrap())).unwrap();
        loop {
            run_for(&mut sup, Duration::from_millis(100), &mut seen);
        }
    }
    let probe = supervisor_with(&fake("good", &[]), chosen());
    if !has_cgroup(&probe, "s2") {
        return;
    }
    drop(probe);
    let dir = scratch("s2");
    let note = dir.join("note");
    let mut shell = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["s2_", "--ignored", "--test-threads=1", "--nocapture"])
        .env("AXIO_S2_NOTE", &note)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(15);
    while !note.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let text = fs::read_to_string(&note).unwrap_or_default();
    if text.is_empty() || text.starts_with("none") {
        println!("REVIEW s2: SKIPPED ({text:?})");
        kill9(shell.id() as i32);
        let _ = shell.wait();
        return;
    }
    let mut lines = text.lines();
    let cgroup = PathBuf::from(lines.next().unwrap());
    let (removed, tree) = (lines.next().unwrap().to_owned(), lines.next().unwrap().to_owned());
    kill9(shell.id() as i32);
    let _ = shell.wait();
    std::thread::sleep(Duration::from_millis(500));
    let before = recheck_pids(&cgroup);
    let mut rows = Vec::new();
    for start in 1..=2 {
        let next = supervisor_with(&fake("good", &[]), chosen());
        rows.push(format!("start {start} swept {:?}", next.swept()));
        drop(next);
    }
    std::thread::sleep(Duration::from_millis(500));
    let after: Vec<i32> = before.iter().copied().filter(|p| running(*p)).collect();
    let still_there = cgroup.exists();
    println!(
        "REVIEW s2: the host ({tree}) removed {removed} lock files; its shell was killed, leaving {} processes in {}; two later shell starts: {rows:?}; the cgroup still there: {still_there}, processes still running: {}",
        before.len(),
        cgroup.file_name().unwrap().to_string_lossy(),
        after.len()
    );
    clear_cgroup(&cgroup);
    assert!(after.is_empty() && !still_there, "a dead shell's hosts are never swept: {rows:?}");
}

// ---------------------------------------------------------------------------------------
// K1 (leftover cgroups; p4 and r2a of the earlier reviews). Linux, cgroup.
// `remove_tree` gives up below 64 levels. A member makes 70 nested cgroups in its own
// cgroup (it may, in namespaces too: the cgroup is its own). The end then cannot remove the
// host's cgroup, and neither can the sweep of any later shell, which uses the same function:
// one cgroup tree and one lock file are left per host end.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn k1_a_member_nests_cgroups_deeper_than_the_removal_goes() {
    let script = r#"own=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
p=${own%/}; i=0; while [ $i -lt 70 ]; do p=$p/d; mkdir "$p" 2>>"$AXIO_OUT/err" || break; i=$((i+1)); done
echo $i > "$AXIO_OUT/depth""#;
    let h = hostile(script, "0");
    let mut sup = supervisor_with(&h.fake, chosen());
    if !has_cgroup(&sup, "k1") {
        return;
    }
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, ready);
    let tree = sup.host_tree(host).unwrap();
    let cgroup = sup.host_cgroup(host).unwrap();
    let depth = pid_file(&mut sup, &mut seen, &h.out, "depth", Duration::from_secs(10));
    end_host("failed", &mut sup, host, &mut seen);
    until(&mut sup, Duration::from_secs(8), &mut seen, ended);
    let said = left(&seen);
    let after_end = cgroup.exists();
    drop(sup);
    let mut starts = Vec::new();
    for start in 1..=2 {
        let next = supervisor_with(&fake("good", &[]), chosen());
        starts.push(format!("start {start} swept {:?}", next.swept()));
        drop(next);
    }
    let after_sweeps = cgroup.exists();
    let lock = fs::read_dir(lock_dir()).map(|d| d.flatten().count()).unwrap_or(0);
    println!(
        "REVIEW k1 ({tree}): the member nested {depth} cgroups; left: {said:?}; the host's cgroup still there after the end: {after_end}; after two later shell starts: {after_sweeps} ({starts:?}); files in the lock directory: {lock}"
    );
    // The probe's own cleanup, deepest first.
    let mut dirs = vec![cgroup.clone()];
    while let Some(next) = dirs.last().map(|d| d.join("d")).filter(|d| d.is_dir()) {
        dirs.push(next);
    }
    for d in dirs.iter().rev() {
        let _ = fs::remove_dir(d);
    }
    assert!(!after_end && !after_sweeps, "the host's cgroup is left for good");
}

// ---------------------------------------------------------------------------------------
// F1 (fallback truthfulness; r6 of the recheck). Linux without a cgroup (`Remembered`).
// Round 2: host and shell are child subreapers, and what a dead host leaves to the shell is
// reported if it "left the shell's session". A host is started in a process group of its
// own, not a session: its helpers are in the shell's session unless they leave it. A helper
// with an empty environment (no mark) in a process group of its own, whose starter exits
// and whose host then dies (here: killed by a member, before any busy scan), is the shell's
// child in the shell's session: not killed, not reported. `left` is `None`.
// The `setsid` row is the documented case: reported, not killed.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn f1_fallback_a_helper_in_the_shells_session_outlives_a_dead_host_unreported() {
    let mut report = Vec::new();
    let mut silent = 0;
    for (what, helper) in [
        (
            "own process group, the shell's session",
            r#"env -i /usr/bin/perl -e 'setpgrp(0,0); exec "/bin/sleep","300"'"#,
        ),
        ("own session (setsid)", "env -i setsid /bin/sleep 300"),
    ] {
        let script = format!(
            r#"( {helper} & echo $! > "$AXIO_OUT/orphan" )
sleep 0.05; kill -9 $PPID"#
        );
        let h = hostile(&script, "0.7");
        let (mut sup, host, mut seen) =
            ready_host(&h.fake, SupervisorConfig { tree: TreePolicy::Remembered, ..config() });
        let tree = sup.host_tree(host).unwrap();
        let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(8));
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let alive = still_running_after(orphan, Duration::from_secs(1));
        let said = left(&seen);
        let parent = fs::read_to_string(format!("/proc/{orphan}/stat"))
            .ok()
            .and_then(|t| t.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(1).map(str::to_owned)))
            .unwrap_or_default();
        report.push(format!(
            "{what} ({tree}): helper running 1 s after Reaped: {alive}; its parent is now {parent} (the shell is {}); left: {said:?}",
            std::process::id()
        ));
        if alive && said.is_none() {
            silent += 1;
        }
        kill9(orphan);
    }
    println!("REVIEW f1: {report:#?}");
    assert_eq!(silent, 0, "{report:#?}");
}

// ---------------------------------------------------------------------------------------
// F2 (fallback truthfulness; r3 of the recheck). Linux without a cgroup (`Remembered`).
// The other side of the same report: every live child of the shell that is in a session of
// its own and started after the host is named in `left`, whoever started it. Here the shell
// itself starts one (as for an external application) while a clean host runs.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn f2_fallback_left_names_a_process_the_shell_started_itself() {
    let (mut sup, host, mut seen) =
        ready_host(&fake("good", &[]), SupervisorConfig { tree: TreePolicy::Remembered, ..config() });
    let tree = sup.host_tree(host).unwrap();
    let mut own = std::process::Command::new("setsid").args(["/bin/sleep", "60"]).spawn().unwrap();
    run_for(&mut sup, Duration::from_millis(300), &mut seen);
    end_host("failed", &mut sup, host, &mut seen);
    until(&mut sup, Duration::from_secs(8), &mut seen, ended);
    let said = left(&seen);
    println!("REVIEW f2 ({tree}): the shell's own child is pid {}; a clean host ended with left: {said:?}", own.id());
    let _ = own.kill();
    let _ = own.wait();
    assert!(said.is_none(), "left names a process no host started: {said:?}");
}

// ---------------------------------------------------------------------------------------
// D1 (the policy: a product shell confines hosts with the launcher or refuses). Linux.
// What a shell gets when it does not ask for more, and what the product shell's source
// accepts from its environment:
// (a) `SupervisorConfig::default()` is `TreePolicy::Cgroup` and `Confine::Best`: without a
//     cgroup the host starts on the fallback.
// (b) `Confine::Namespaces` ("or the host does not start") with the default tree policy and
//     no cgroup: the host starts all the same, unconfined, on the fallback.
// (c) shell-ui reads `AXIO_DEV_TREE=fallback` in every build.
// (a) and (b) need a session without a writable cgroup (a plain ssh login).
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn d1_the_ways_a_shell_reaches_the_fallback() {
    let mut rows = Vec::new();
    let mut failures = 0;
    let defaults = SupervisorConfig::default();
    rows.push(format!("(a) defaults: tree {:?}, confine {:?}", defaults.tree, defaults.confine));
    for (what, cfg) in [
        // Round 3: the tests' `config()` asks for the development policies explicitly, so
        // the defaults are taken from `SupervisorConfig::default()` here.
        ("(a) default policy", SupervisorConfig { tree: defaults.tree, confine: defaults.confine, ..config() }),
        ("(b) Confine::Namespaces, default tree", SupervisorConfig { confine: Confine::Namespaces, ..config() }),
        (
            "(-) the product's",
            SupervisorConfig { tree: TreePolicy::RequireCgroup, confine: Confine::Namespaces, ..config() },
        ),
    ] {
        let mut sup = supervisor_with(&fake("good", &[]), cfg);
        let boundary = sup.tree_boundary();
        let started = match sup.ensure_host(&slot(), Start::User) {
            Ok(host) => {
                let mut seen = Vec::new();
                until(&mut sup, Duration::from_secs(5), &mut seen, ready);
                let tree = sup.host_tree(host).unwrap();
                seen.extend(sup.fail_host(host, "test_kill", None));
                until(&mut sup, Duration::from_secs(8), &mut seen, ended);
                format!("host started: {tree}")
            }
            Err(refusal) => format!("refused: {refusal:?}"),
        };
        if started.contains("remembered") && !what.starts_with("(-)") {
            failures += 1;
        }
        rows.push(format!("{what}: boundary {boundary:?}; {started}"));
    }
    let engine = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/native/shell-ui/src/engine.rs");
    let source = fs::read_to_string(&engine).unwrap_or_default();
    let switch: Vec<&str> = source.lines().filter(|l| l.contains("AXIO_DEV_TREE") && l.contains("env::var")).collect();
    let guarded = source.contains("cfg!(debug_assertions)") || source.contains("cfg(debug_assertions)");
    rows.push(format!("(c) shell-ui: {switch:?}; behind debug_assertions or a feature: {guarded}"));
    if !switch.is_empty() && !guarded {
        failures += 1;
    }
    println!("REVIEW d1: {rows:#?}");
    assert_eq!(failures, 0, "{rows:#?}");
}
