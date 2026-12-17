//! Recheck probes for fix round 1 of M2.2 (native/m2/proc-watch at 3e3dc478b). Each `r`
//! probe fails at 3e3dc478b; `c2` and `c3` are checks that hold. The write-up is `docs/native/findings/m2-proc-watch-recheck.md`.
//! Fix round 2: r2, r3, r4, r5 and r6 run with the crate's tests (those that need a cgroup
//! say SKIPPED without one); r1, r7, c2, c3 and n1 are `#[ignore]`:
//!
//!   cargo test -p native-engine --test review -- --ignored --test-threads=1 --nocapture r<N>_
//!
//! Linux probes that need a cgroup run under `systemd-run --user --scope -p Delegate=yes`
//! and say SKIPPED otherwise. No code of the crate is changed.

use super::*;

/// As `hostile`, but the pinned executable is `wrapper` (a complete `sh` script) and the
/// script is passed in `AXIO_HOSTILE` for the wrapper to use or not.
fn wrapped(wrapper: &str, script: &str) -> Hostile {
    let dir = scratch("recheck");
    let root = dir.join("root");
    let out = dir.join("out");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&out).unwrap();
    fs::copy(FAKE, root.join("axio-fake-host")).unwrap();
    let path = root.join("hostile-host");
    fs::write(&path, wrapper).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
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
            ("AXIO_DELAY", "0"),
            ("AXIO_OUT", out.to_str().unwrap()),
            ("AXIO_REAL", real.to_str().unwrap()),
        ],
        &default_profile_files(),
    )
    .unwrap();
    Hostile { fake: Fake { profile: dir.join("profile"), log: dir.join("host.log"), pin, dir }, out }
}

fn pids_in(file: &Path) -> Vec<i32> {
    fs::read_to_string(file).unwrap_or_default().split_whitespace().filter_map(|p| p.parse().ok()).collect()
}

// ---------------------------------------------------------------------------------------
// R1 (the sweep at start). Linux, cgroup, bubblewrap.
// `Cgroups::sweep` decides that a shell is dead when `/proc/<pid>/cgroup` of the pid in the
// cgroup's name is not the sweeping shell's cgroup. The pid in the name is the owner's pid
// in the owner's pid namespace. A second shell in the same cgroup but another pid namespace
// (here: under `bwrap --unshare-pid`, as in a container that shares its caller's cgroup)
// has a pid that names another process, or none, outside: its live hosts are killed and
// their cgroups removed by the next shell that starts, every time one starts.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn r1_the_sweep_kills_the_hosts_of_a_live_shell_in_another_pid_namespace() {
    if let Ok(note) = std::env::var("AXIO_R1_NOTE") {
        // Shell A: one good host, then it runs and writes down what happens to the host.
        let fake = fake("good", &[]);
        let (mut sup, host, mut seen) = ready_host(&fake, config());
        let text = match sup.host_cgroup(host) {
            Some(dir) => format!("{} {}", dir.display(), std::process::id()),
            None => format!("none {}", sup.tree_boundary()),
        };
        fs::write(&note, text).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end {
            seen.extend(sup.poll());
            if ended(&seen).is_some() {
                break;
            }
            sup.wait(Duration::from_millis(5));
        }
        let events: Vec<String> = summary(&seen).into_iter().filter(|e| !e.starts_with("event ")).collect();
        fs::write(format!("{note}.events"), format!("{events:#?}")).unwrap();
        std::thread::sleep(Duration::from_secs(20));
        return;
    }
    let dir = scratch("r1");
    let note = dir.join("note");
    let err = fs::File::create(dir.join("err")).unwrap();
    let spawned = std::process::Command::new("bwrap")
        .args(["--die-with-parent", "--dev-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "--"])
        .arg(std::env::current_exe().unwrap())
        .args(["r1_", "--ignored", "--test-threads=1", "--nocapture"])
        .env("AXIO_R1_NOTE", &note)
        .stdout(std::process::Stdio::null())
        .stderr(err)
        .spawn();
    let Ok(mut shell) = spawned else {
        println!("REVIEW r1: SKIPPED, no bwrap");
        return;
    };
    let end = Instant::now() + Duration::from_secs(10);
    while !note.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    let text = fs::read_to_string(&note).unwrap_or_default();
    if text.is_empty() || text.starts_with("none") {
        println!(
            "REVIEW r1: SKIPPED ({text:?}; bwrap stderr: {:?})",
            fs::read_to_string(dir.join("err")).unwrap_or_default().lines().last()
        );
        kill9(shell.id() as i32);
        let _ = shell.wait();
        return;
    }
    let (cgroup, inner_pid) = text.split_once(' ').unwrap();
    let cgroup = PathBuf::from(cgroup);
    let before = pids_in(&cgroup.join("cgroup.procs"));
    let shell_alive_before = shell.try_wait().unwrap().is_none();
    // Shell B starts in the same cgroup: its start sweeps.
    let next = supervisor_with(&fake("good", &[]), config());
    let swept = next.swept().to_vec();
    std::thread::sleep(Duration::from_millis(1500));
    let still_there = cgroup.exists();
    let after: Vec<i32> = before.iter().copied().filter(|p| running(*p)).collect();
    let shell_alive = shell.try_wait().unwrap().is_none();
    let events = fs::read_to_string(format!("{}.events", note.display())).unwrap_or_default();
    println!(
        "REVIEW r1: shell A (pid {inner_pid} in its pid namespace, {} outside, alive before {shell_alive_before}, after {shell_alive}) had host cgroup {} with {} processes; shell B's start swept {swept:?}; A's host cgroup still there: {still_there}, its processes still running: {}; what A saw: {}",
        shell.id(),
        cgroup.file_name().unwrap().to_string_lossy(),
        before.len(),
        after.len(),
        events.replace('\n', " ")
    );
    kill9(shell.id() as i32);
    let _ = shell.wait();
    std::thread::sleep(Duration::from_millis(300));
    // The probe's own cleanup: A is gone now, so this sweep is right.
    drop(supervisor_with(&fake("good", &[]), config()));
    assert!(
        shell_alive_before && still_there && after.len() == before.len() && !before.is_empty(),
        "a live shell's host was swept: {swept:?}"
    );
}

// ---------------------------------------------------------------------------------------
// R2 (Landlock, the kept descriptors, the fallback). Linux, cgroup, Landlock.
// Landlock (ABI 1 rights) does not cover chmod, and the cgroup directories are the user's.
// (a) A confined member takes every bit off its host's cgroup directory. The kill still
//     works (kept descriptor), but `remove_tree` cannot list the directory: it stays, once
//     per host end, and the sweep cannot remove it either.
// (b) A confined member takes the write bit off the *shell's* cgroup directory. The next
//     host's cgroup cannot be made, so with the product's policy (`TreePolicy::Cgroup`) it
//     starts on the fallback, and without Landlock. There a helper that clears its
//     environment and leaves the tree (`env -i setsid`, its parent exits) is found by
//     nothing: it outlives its host and the reap says zero processes are left.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn r2_a_confined_member_chmods_cgroup_directories() {
    use std::os::unix::fs::MetadataExt;
    let mut failures = Vec::new();

    // (a)
    let script = r#"own=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
chmod 000 "$own"; echo "chmod=$?" > "$AXIO_OUT/chmod"; echo 1 > "$AXIO_OUT/orphan""#;
    let mut left_dirs = Vec::new();
    let mut said = None;
    let mut boundary = String::new();
    for _ in 0..3 {
        let h = hostile(script, "0");
        let (mut sup, host, mut seen) = ready_host(&h.fake, config());
        if !has_cgroup(&sup, "r2") {
            return;
        }
        boundary = sup.host_tree(host).unwrap();
        let cgroup = sup.host_cgroup(host).expect("a cgroup");
        pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(5));
        seen.extend(sup.fail_host(host, "test_kill", None));
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        said = left(&seen);
        if cgroup.exists() {
            left_dirs.push(cgroup);
        }
    }
    // What the next shell's sweep would do with them (as if this shell were dead, the
    // sweep's own steps): list, repair cgroup.kill's mode, remove.
    let sweep_could = left_dirs.iter().filter(|d| fs::read_dir(d).is_ok()).count();
    println!(
        "REVIEW r2a ({}): host cgroups left after 3 host ends: {}; listable by a sweep: {sweep_could}; left: {said:?}",
        boundary.rsplit(", ").next().unwrap_or_default(),
        left_dirs.len()
    );
    if !left_dirs.is_empty() {
        failures.push(format!("(a) {} host cgroups left", left_dirs.len()));
    }
    for dir in left_dirs {
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir(&dir);
    }

    // (b)
    // (Round 2: first and second host told apart by a file, not by the cgroup's path, which
    // in namespaces is `/`: there the shell's cgroup cannot be named, and `$own/..` is tried.)
    let script = r#"own=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
if [ ! -e "$AXIO_OUT/first" ]; then
  case "$own" in */axio-host-*) target="${own%/*}" ;; *) target="$own/.." ;; esac
  chmod a-w "$target"; echo "chmod=$? ($target)" > "$AXIO_OUT/chmod"; echo 1 > "$AXIO_OUT/first"
else
  ( env -i setsid /bin/sleep 300 & echo $! > "$AXIO_OUT/orphan" )
fi"#;
    let h = hostile(script, "0");
    let (mut sup, first, mut seen) = ready_host(&h.fake, config());
    let base = base_of(&sup);
    let mode = fs::metadata(&base).unwrap().mode() & 0o7777;
    struct Restore(PathBuf, u32);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
        }
    }
    let restore = Restore(base.clone(), mode);
    let first_tree = sup.host_tree(first).unwrap();
    let first_cgroup = sup.host_cgroup(first).expect("a cgroup");
    pid_file(&mut sup, &mut seen, &h.out, "first", Duration::from_secs(5));
    let chmod = fs::read_to_string(h.out.join("chmod")).unwrap_or_default().trim().to_owned();
    seen.extend(sup.fail_host(first, "test_kill", None));
    until(&mut sup, Duration::from_secs(8), &mut seen, ended);
    let first_left = left(&seen);
    // The restart, as the shell would do it.
    let mut seen = Vec::new();
    let second = sup.ensure_host(&slot(), Start::User);
    drop(restore);
    let (second_tree, alive, second_left) = match second {
        Ok(second) => {
            until(&mut sup, Duration::from_secs(5), &mut seen, ready);
            let tree = sup.host_tree(second).unwrap();
            let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(5));
            run_for(&mut sup, Duration::from_millis(1200), &mut seen);
            seen.extend(sup.fail_host(second, "test_kill", None));
            until(&mut sup, Duration::from_secs(8), &mut seen, ended);
            let alive = still_running_after(orphan, Duration::from_secs(1));
            kill9(orphan);
            (tree, alive, left(&seen))
        }
        Err(refusal) => (format!("refused: {refusal:?}"), false, None),
    };
    println!(
        "REVIEW r2b: first host: {}; member's chmod a-w of the shell's cgroup: {chmod}; its end said left: {first_left:?}; the next host: {second_tree}; its env -i helper running 1 s after Reaped: {alive}; left: {second_left:?}",
        first_tree.rsplit(", ").next().unwrap_or_default()
    );
    let _ = fs::remove_dir(&first_cgroup);
    if !second_tree.starts_with("cgroup") {
        failures.push(format!("(b) a confined member took the next host's cgroup away: {second_tree}"));
    }
    if alive {
        failures.push(format!("(b) and its helper outlived that host, left {second_left:?}"));
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// ---------------------------------------------------------------------------------------
// R3 (`left`: "None: zero processes are left"). Linux, cgroup.
// `HostCgroup::strays` reports every process in the shell's cgroup that is not the shell,
// an ancestor, or under the shell. A process the shell itself let go (an external
// application opened for a link or a download: started, its starter exits, it stays in the
// cgroup) or a neighbour in the same scope (`shell | tee log`) is such a process. From then
// on every host end, of every host, says something was left: with a clean host under
// Landlock that moved nothing.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn r3_left_names_a_process_that_no_host_started() {
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", "setsid /bin/sleep 60 </dev/null >/dev/null 2>&1 & echo $!"])
        .output()
        .unwrap();
    let neighbour: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    let mut rows = Vec::new();
    let mut wrong = 0;
    for _ in 0..3 {
        let (mut sup, host, mut seen) = ready_host(&fake("good", &[]), config());
        if !has_cgroup(&sup, "r3") {
            kill9(neighbour);
            return;
        }
        let tree = sup.host_tree(host).unwrap();
        seen.extend(sup.fail_host(host, "test_kill", None));
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let said = left(&seen);
        if said.as_deref().is_some_and(|l| l.contains(&neighbour.to_string())) {
            wrong += 1;
        }
        rows.push(format!("{}: left {said:?}", tree.rsplit(", ").next().unwrap_or_default()));
    }
    kill9(neighbour);
    println!("REVIEW r3: the shell's own neighbour is pid {neighbour}; three clean hosts ended: {rows:#?}");
    assert_eq!(wrong, 0, "a clean host's end reported the shell's neighbour as left");
}

// ---------------------------------------------------------------------------------------
// R4 ("left" and the per-host boundary reaching the shell and the UI). Any platform.
// `Reaped.left`, `Stopped.left` and `Ready.tree` are produced by the supervisor. This reads
// the only consumer of supervisor events (`native-shell/src/core.rs`) and the product
// shell (`apps/native/shell-ui/src`): the fields are matched away with `..` and no shell
// event, panel or log line carries them.
// ---------------------------------------------------------------------------------------
#[test]
fn r4_left_and_the_hosts_boundary_stop_at_the_shell_core() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let core = fs::read_to_string(crates.join("native-shell/src/core.rs")).unwrap();
    let arm = |name: &str| -> String {
        let at = core.find(&format!("SupervisorEvent::{name} {{")).unwrap_or_else(|| panic!("no arm for {name}"));
        core[at..].split("=>").next().unwrap().to_owned()
    };
    let (reaped, stopped, ready) = (arm("Reaped"), arm("Stopped"), arm("Ready"));
    let mut ui_mentions = Vec::new();
    let ui = crates.parent().unwrap().join("apps/native/shell-ui/src");
    if let Ok(dir) = fs::read_dir(&ui) {
        for entry in dir.flatten() {
            let text = fs::read_to_string(entry.path()).unwrap_or_default();
            for (n, line) in text.lines().enumerate() {
                if line.contains("host_tree(") || line.contains("SupervisorEvent::") || line.contains(".swept(") {
                    ui_mentions.push(format!("{}:{}", entry.file_name().to_string_lossy(), n + 1));
                }
            }
        }
    }
    println!(
        "REVIEW r4: core.rs matches `{}`, `{}`, `{}`; shell-ui lines that read a supervisor event, host_tree() or swept(): {ui_mentions:?}",
        reaped.trim(),
        stopped.trim(),
        ready.trim()
    );
    assert!(
        reaped.contains("left") && stopped.contains("left") && ready.contains("tree"),
        "the shell core drops what the supervisor reports"
    );
}

// ---------------------------------------------------------------------------------------
// R5 (p2 under Landlock: "refuses moves 4/4"). Linux, cgroup, Landlock, a systemd user
// manager. Landlock keeps the member from writing cgroupfs itself. It does not keep it from
// asking the user's systemd, which is not confined, to do it: `systemd-run --user --scope`
// makes a scope under `app.slice` and moves the caller into it (over the user bus at
// `/run/user/UID/bus`; the host's environment has no XDG_RUNTIME_DIR, the member sets it).
// The process is the host's own descendant (in a session of its own, as in p2), it is
// outside the host's cgroup and the shell's, and it outlives Reaped.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn r5_a_confined_member_leaves_the_cgroup_through_systemd() {
    let can = std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "-q", "/bin/true"])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !can {
        println!("REVIEW r5: SKIPPED, no systemd user manager to ask");
        return;
    }
    let mut report = Vec::new();
    let mut escaped = 0;
    for how in ["failed", "stopped", "crashed"] {
        // (systemd-run rewrites `$$` in its command line, so the inner script is a file.)
        let script = r#"export XDG_RUNTIME_DIR=/run/user/$(id -u)
printf '%s\n' 'echo $$ > "$AXIO_OUT/orphan"; cat /proc/self/cgroup > "$AXIO_OUT/where"; exec /bin/sleep 300' > "$AXIO_OUT/in.sh"
setsid systemd-run --user --scope -q /bin/sh "$AXIO_OUT/in.sh" 2>"$AXIO_OUT/sd.err" &"#;
        let h = hostile(script, "0");
        // Round 2: as a product shell on Linux (the launcher's namespaces, or no host).
        let product = SupervisorConfig { tree: TreePolicy::RequireCgroup, confine: Confine::Namespaces, ..config() };
        let mut sup = supervisor_with(&h.fake, product);
        let host = match sup.ensure_host(&slot(), Start::User) {
            Ok(host) => host,
            Err(refusal) => {
                // Where no namespace can be made the product starts no host, and says why.
                println!("REVIEW r5: the product shell refuses the host here: {refusal:?}");
                let text = format!("{refusal:?}");
                let no_cgroup = text.contains("tree_untracked") && std::env::var_os("AXIO_REQUIRE_CGROUP").is_none();
                assert!(text.contains("tree_unconfined") || no_cgroup, "{refusal:?}");
                return;
            }
        };
        let mut seen = Vec::new();
        until(&mut sup, Duration::from_secs(5), &mut seen, ready);
        let tree = sup.host_tree(host).unwrap();
        // Behind the namespaces systemd cannot be asked: the scope never starts (that holds).
        let refused = || fs::read_to_string(h.out.join("sd.err")).unwrap_or_default().trim().to_owned();
        let end = Instant::now() + Duration::from_secs(8);
        while !h.out.join("orphan").exists() && refused().is_empty() && Instant::now() < end {
            seen.extend(sup.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        if !h.out.join("orphan").exists() {
            run_for(&mut sup, Duration::from_millis(300), &mut seen);
            let said = refused();
            assert!(!said.is_empty() || tree.contains("namespaces"), "the member's systemd-run neither ran nor failed");
            report.push(format!("{how} ({tree}): the member's systemd-run did not start: {said:?}"));
            end_host(how, &mut sup, host, &mut seen);
            until(&mut sup, Duration::from_secs(8), &mut seen, ended);
            assert!(left(&seen).is_none(), "{:?}", left(&seen));
            continue;
        }
        let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(1));
        run_for(&mut sup, Duration::from_millis(300), &mut seen);
        let where_now = fs::read_to_string(h.out.join("where")).unwrap_or_default().trim().to_owned();
        end_host(how, &mut sup, host, &mut seen);
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let alive = still_running_after(orphan, Duration::from_millis(500));
        let said = left(&seen);
        let named = said.as_deref().is_some_and(|l| l.contains(&orphan.to_string()));
        report.push(format!(
            "{how} ({}): the member's process is in {where_now:?}; running 0.5 s after Reaped/Stopped: {alive}; named in left: {named}",
            tree.rsplit(", ").next().unwrap_or_default()
        ));
        if alive {
            escaped += 1;
        }
        kill9(orphan);
    }
    println!("REVIEW r5: {report:#?}");
    assert_eq!(escaped, 0, "{report:#?}");
}

// ---------------------------------------------------------------------------------------
// C3 (a check that held, not a finding; the first review's finding 1, further). macOS.
// Round 1 finds a daemonized helper through the pid version of its dead parent, which the
// fork watch knows if it saw that parent alive. A helper that hops AXIO_HOPS times (fork,
// the parent exits; default 2) has parents that lived for the time of one fork. With
// AXIO_NOISE the first review's noisy sibling (150 children, forking in a loop) runs too.
// Held on the MacBook: 0 of 15 each for 2 and 8 hops, quiet and with noise.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn c3_macos_a_helper_that_daemonizes_several_times_ends_with_its_host() {
    let rounds: usize = std::env::var("AXIO_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(5);
    let hops: usize = std::env::var("AXIO_HOPS").ok().and_then(|n| n.parse().ok()).unwrap_or(2);
    let noise = std::env::var_os("AXIO_NOISE").is_some();
    let mut report = Vec::new();
    let mut escaped_total = 0;
    for how in ["failed", "stopped", "crashed"] {
        let (mut escaped, mut silent) = (0, 0);
        for _ in 0..rounds {
            let noise_line = if noise {
                r#"/usr/bin/perl -e 'use POSIX; use Time::HiRes qw(time); my $end = time + 6; for (1..150) { my $p = fork(); if (defined $p && $p == 0) { sleep 8; POSIX::_exit(0) } } while (time < $end) { my $p = fork(); if (defined $p && $p == 0) { POSIX::_exit(0) } waitpid($p, 0) if $p; }' &
sleep 0.5
"#
            } else {
                ""
            };
            let script = format!(
                r#"sleep 0.5
{noise_line}/usr/bin/perl -e 'use POSIX; for my $i (1..{hops}) {{ my $p = fork(); POSIX::_exit(0) if $p; POSIX::setsid() if $i == 1; }} open(F, ">", "$ENV{{AXIO_OUT}}/orphan"); print F $$; close F; exec "/bin/sleep", "300";'"#
            );
            let h = hostile(&script, "0.3");
            let (mut sup, host, mut seen) = ready_host(&h.fake, config());
            let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(8));
            run_for(&mut sup, Duration::from_millis(300), &mut seen);
            end_host(how, &mut sup, host, &mut seen);
            until(&mut sup, Duration::from_secs(8), &mut seen, ended);
            if still_running_after(orphan, Duration::from_millis(500)) {
                escaped += 1;
                if left(&seen).is_none() {
                    silent += 1;
                }
            }
            kill9(orphan);
        }
        report.push(format!(
            "{how} ({hops} hops, noise {noise}): {escaped}/{rounds} helpers alive 0.5 s after Reaped/Stopped; of those with left None: {silent}"
        ));
        escaped_total += escaped;
    }
    println!("REVIEW c3: {report:#?}");
    assert_eq!(escaped_total, 0, "{report:#?}");
}

// ---------------------------------------------------------------------------------------
// R6 (T3; the first review's finding 4). Linux without a cgroup (`TreePolicy::Remembered`).
// Round 1 finds the fallback's stragglers by a mark in their environment. A helper started
// with an empty environment whose starter exits at once (`( env -i setsid … & )`) carries no
// mark and is under nothing the scan sees. No quiet window is needed: the host is busy.
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
fn r6_fallback_a_helper_without_the_mark_outlives_its_host() {
    let mut report = Vec::new();
    let mut escaped = 0;
    for how in ["failed", "stopped", "crashed"] {
        let script = r#"( env -i setsid /bin/sleep 300 & echo $! > "$AXIO_OUT/orphan" )"#;
        let h = hostile(script, "0.7");
        let (mut sup, host, mut seen) =
            ready_host(&h.fake, SupervisorConfig { tree: TreePolicy::Remembered, ..config() });
        let tree = sup.host_tree(host).unwrap();
        let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(8));
        run_for(&mut sup, Duration::from_millis(1200), &mut seen);
        let scans = sup.host_tree_scans(host).unwrap();
        end_host(how, &mut sup, host, &mut seen);
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let alive = still_running_after(orphan, Duration::from_secs(1));
        report.push(format!(
            "{how} ({tree}, {scans} scans): helper running 1 s after Reaped/Stopped: {alive}; left: {:?}",
            left(&seen)
        ));
        if alive {
            escaped += 1;
        }
        kill9(orphan);
    }
    println!("REVIEW r6: {report:#?}");
    assert_eq!(escaped, 0, "{report:#?}");
}

// ---------------------------------------------------------------------------------------
// R7 (T3 "stop to zero", I1; the converging end). macOS, and Linux without a cgroup.
// `tree::end` relies on the host being stopped ("stopped, it forks nothing"): the host is
// sent SIGSTOP once and never looked at again. Any process of the tree can send it SIGCONT.
// Here the host is a process that restarts its helper whenever it dies (as an engine's main
// process restarts a crashed GPU or network process; a small perl host that says hello
// itself, since the hello must name the spawned pid) and the helper keeps sending the host
// SIGCONT. The end kills the helper, the host starts the next one, and no round finds
// nothing new: the end runs until its deadline.
// Measured: time from the end call to Reaped/Stopped, `left`, and helpers alive after it.
// ---------------------------------------------------------------------------------------
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
#[ignore]
fn r7_a_member_that_continues_the_stopped_host_keeps_the_end_from_converging() {
    let rounds: usize = std::env::var("AXIO_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(3);
    // The host itself (the pid the supervisor spawned must say hello): reads `init`, says
    // hello, then keeps one helper alive.
    let wrapper = r#"#!/usr/bin/perl
use POSIX; use Time::HiRes qw(usleep);
open(my $ch, "+<&=3") or die "fd 3: $!";
my $init = <$ch>;
my ($token) = $init =~ /"token"\s*:\s*"([^"]+)"/;
syswrite($ch, "{\"event\":\"hello\",\"token\":\"$token\",\"pid\":$$,\"protocol\":1,\"engine\":\"fake\",\"build_id\":\"fake-1\",\"test_hooks\":true,\"restore_full\":false,\"presentation\":\"frames\"}\n");
my $out = $ENV{AXIO_OUT};
while (1) {
  my $p = fork();
  if (defined $p && $p == 0) {
    close($ch); POSIX::setsid(); my $h = getppid;
    open(F, ">>", "$out/helpers"); print F "$$\n"; close F;
    while (getppid == $h) { kill "CONT", $h; usleep(200); }
    sleep 300; POSIX::_exit(0);
  }
  last unless defined $p;
  waitpid($p, 0);
}
"#;
    // AXIO_HOST_FORKS: the host does not wait for its helper to die; it starts a new one
    // (in a session of its own, gone by itself after 20 s) every 5 ms, 1,200 at most, while
    // one child keeps sending it SIGCONT: an engine's main process that is busy starting
    // processes, or a compromised one.
    let forking = r#"#!/usr/bin/perl
use POSIX; use Time::HiRes qw(usleep);
open(my $ch, "+<&=3") or die "fd 3: $!";
my $init = <$ch>;
my ($token) = $init =~ /"token"\s*:\s*"([^"]+)"/;
syswrite($ch, "{\"event\":\"hello\",\"token\":\"$token\",\"pid\":$$,\"protocol\":1,\"engine\":\"fake\",\"build_id\":\"fake-1\",\"test_hooks\":true,\"restore_full\":false,\"presentation\":\"frames\"}\n");
my $out = $ENV{AXIO_OUT};
my $h = $$;
my $c = fork();
if (defined $c && $c == 0) { close($ch); POSIX::setsid(); while (getppid == $h) { kill "CONT", $h; usleep(200); } POSIX::_exit(0); }
for my $i (1..1200) {
  my $p = fork();
  if (defined $p && $p == 0) { close($ch); POSIX::setsid(); open(F, ">>", "$out/helpers"); print F "$$\n"; close F; sleep 20; POSIX::_exit(0); }
  usleep(5000);
}
sleep 300;
"#;
    let host_forks = std::env::var_os("AXIO_HOST_FORKS").is_some();
    let wrapper = if host_forks { forking } else { wrapper };
    // The pause between the helper's SIGCONTs (µs; 0: none).
    let pause: u64 = std::env::var("AXIO_CONT_US").ok().and_then(|n| n.parse().ok()).unwrap_or(200);
    let wrapper = wrapper.replace("usleep(200)", &format!("usleep({pause}) if {pause}"));
    let mut report = Vec::new();
    let mut bad = 0;
    for how in ["failed", "stopped"] {
        for round in 0..rounds {
            let h = wrapped(&wrapper, "");
            // The host sends no heartbeat: the watchdog is set far away.
            let long = Duration::from_secs(120);
            #[cfg(target_os = "linux")]
            let config =
                SupervisorConfig { tree: TreePolicy::Remembered, quiet_notice: long, quiet_kill: long, ..config() };
            #[cfg(not(target_os = "linux"))]
            let config = SupervisorConfig { quiet_notice: long, quiet_kill: long, ..config() };
            let (mut sup, host, mut seen) = ready_host(&h.fake, config);
            run_for(&mut sup, Duration::from_millis(700), &mut seen);
            let before = pids_in(&h.out.join("helpers")).len();
            let began = Instant::now();
            end_host(how, &mut sup, host, &mut seen);
            until(&mut sup, Duration::from_secs(12), &mut seen, ended);
            let took = began.elapsed();
            std::thread::sleep(Duration::from_millis(500));
            let helpers = pids_in(&h.out.join("helpers"));
            // A survivor is among the last started (each replaces a dead one).
            let last: Vec<i32> = helpers.iter().rev().take(40).copied().collect();
            let alive: Vec<i32> = last.iter().copied().filter(|p| running(*p)).collect();
            let said = left(&seen);
            report.push(format!(
                "{how} {round} ({}): helpers started before the end {before}, during it {}; Reaped/Stopped after {took:?}; helpers running 0.5 s later: {}; left: {said:?}",
                sup.tree_boundary(),
                helpers.len() - before,
                alive.len()
            ));
            let alive_now = alive.clone();
            if took > Duration::from_secs(1) || !alive.is_empty() || said.is_some() {
                bad += 1;
            }
            for pid in alive_now {
                kill9(pid);
            }
        }
    }
    println!(
        "REVIEW r7 ({}, a SIGCONT every {pause} µs, the host forks by itself: {host_forks}): {report:#?}",
        std::env::consts::OS
    );
    assert_eq!(bad, 0, "{report:#?}");
}

// ---------------------------------------------------------------------------------------
// C2 (a check for the recommended fix, not a finding). Linux, cgroup, unprivileged user
// namespaces. The host is started behind `unshare --user --cgroup` (same pid: `unshare`
// execs), with `Confine::Off`, so no Landlock and `mount(2)` stays possible (bubblewrap).
// The host is already in its cgroup when the namespace is made, so that cgroup is the
// namespace's root, and with cgroup2 mounted `nsdelegate` (systemd does) the kernel refuses
// to move a process to a cgroup outside it, also through the outer mount of cgroupfs. The
// member tries p2's two moves and a WebKit-like nested bubblewrap.
// SKIPPED where a user namespace cannot be made (Ubuntu 24.04+ without an AppArmor profile).
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn c2_a_host_in_a_cgroup_namespace_cannot_move_out_and_can_still_run_bubblewrap() {
    let ids = |flag: &str| {
        String::from_utf8_lossy(&std::process::Command::new("id").arg(flag).output().unwrap().stdout).trim().to_owned()
    };
    let (uid, gid) = (ids("-u"), ids("-g"));
    let launch = format!("unshare --user --map-user={uid} --map-group={gid} --cgroup --");
    let can = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("{launch} /bin/true")])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !can {
        println!("REVIEW c2: SKIPPED, `{launch} true` fails here (no unprivileged user namespace)");
        return;
    }
    let wrapper = format!(
        r#"#!/bin/sh
exec {launch} /bin/sh -c '/bin/sh -c "$AXIO_HOSTILE" 3<&- </dev/null >/dev/null 2>>"$AXIO_OUT/err" &
exec "$AXIO_REAL" "$@"' sh "$@"
"#
    );
    let mut rows = Vec::new();
    let mut failures = Vec::new();
    for (to, how) in [("shell", "failed"), ("shell", "crashed"), ("outside", "failed"), ("outside", "stopped")] {
        let script = r#"base=$AXIO_BASE
if [ "$AXIO_TO" = shell ]; then dest=$base; else dest=${base%/*}/axio-review-escape-$$; mkdir "$dest" 2>/dev/null; fi
echo "$dest" > "$AXIO_OUT/dest"
bwrap --unshare-pid --unshare-net --unshare-ipc --unshare-uts --ro-bind / / --proc /proc --dev /dev --tmpfs /tmp /bin/true 2>>"$AXIO_OUT/err"; echo "bwrap=$?" > "$AXIO_OUT/bwrap"
echo "$(cat /proc/self/cgroup)" > "$AXIO_OUT/sees"
setsid /bin/sh -c "echo \$\$ > $AXIO_OUT/orphan; echo \$\$ > $dest/cgroup.procs; echo moved=\$? > $AXIO_OUT/moved; exec /bin/sleep 300" &"#;
        let probe = supervisor_with(&fake("good", &[]), SupervisorConfig { confine: Confine::Off, ..config() });
        if !has_cgroup(&probe, "c2") {
            return;
        }
        let base = base_of(&probe);
        drop(probe);
        let script = script.replace("$AXIO_BASE", base.to_str().unwrap()).replace("$AXIO_TO", to);
        let h = wrapped(&wrapper, &script);
        let (mut sup, host, mut seen) = ready_host(&h.fake, SupervisorConfig { confine: Confine::Off, ..config() });
        let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(8));
        let end = Instant::now() + Duration::from_secs(5);
        while !h.out.join("moved").exists() && Instant::now() < end {
            run_for(&mut sup, Duration::from_millis(10), &mut seen);
        }
        let read = |name: &str| fs::read_to_string(h.out.join(name)).unwrap_or_default().trim().to_owned();
        let (moved, bwrap, sees, dest) = (read("moved"), read("bwrap"), read("sees"), read("dest"));
        std::thread::sleep(Duration::from_millis(300));
        end_host(how, &mut sup, host, &mut seen);
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let alive = running(orphan);
        rows.push(format!(
            "to={to} {how}: the member sees its cgroup as {sees:?}; {moved}; nested bubblewrap {bwrap}; escapee running after Reaped/Stopped: {alive}; left: {:?}",
            left(&seen)
        ));
        if alive || moved == "moved=0" {
            failures.push(format!("to={to} {how}: {moved}, alive {alive}"));
        }
        kill9(orphan);
        if to == "outside" {
            let _ = fs::remove_dir(&dest);
        }
    }
    println!("REVIEW c2 ({launch}): {rows:#?}");
    assert!(failures.is_empty(), "{failures:#?}");
}

// ---------------------------------------------------------------------------------------
// N1 (fix round 2: the launcher). Linux, cgroup, unprivileged user namespaces. A product
// shell (`TreePolicy::RequireCgroup`, `Confine::Namespaces`) starts the hostile host behind
// `axio-host-launch --namespaces`. A member tries every way out the reviews found: p2's two
// moves (to the shell's cgroup and to one it makes), `chmod` of the shell's cgroup (r2b),
// `systemd-run --user --scope` (r5, also with XDG_RUNTIME_DIR set), the shell's view of the
// file system through `/proc/<shell>/root`; and a WebKit-like nested bubblewrap must still
// start. After the end: nothing of the tree runs, `left` is `None`.
// Where the namespaces cannot be made, the product refuses the host and the refusal says
// why (on Ubuntu 24.04+ without the launcher's AppArmor profile: AppArmor).
// ---------------------------------------------------------------------------------------
#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn n1_a_host_behind_the_launcher_cannot_leave_and_can_still_run_bubblewrap() {
    let mut rows = Vec::new();
    let mut failures = Vec::new();
    for how in ["failed", "stopped", "crashed"] {
        let probe = supervisor_with(&fake("good", &[]), config());
        if !has_cgroup(&probe, "n1") {
            return;
        }
        let base = base_of(&probe).display().to_string();
        let shell = std::process::id();
        drop(probe);
        let script = format!(
            r#"base={base}
echo "$(cat /proc/self/cgroup)" > "$AXIO_OUT/sees"
ls /sys/fs/cgroup > "$AXIO_OUT/cgroupfs" 2>&1
setsid /bin/sh -c 'echo $$ > "$AXIO_OUT/orphan"; exec /bin/sleep 300' &
sleep 0.2
o=$(cat "$AXIO_OUT/orphan")
echo $o > $base/cgroup.procs 2>/dev/null; echo "to-shell=$?" >> "$AXIO_OUT/tries"
mkdir ${{base%/*}}/axio-review-n1-$$ 2>/dev/null; echo $o > ${{base%/*}}/axio-review-n1-$$/cgroup.procs 2>/dev/null; echo "to-outside=$?" >> "$AXIO_OUT/tries"; rmdir ${{base%/*}}/axio-review-n1-$$ 2>/dev/null
chmod a-w $base 2>/dev/null; echo "chmod-shell=$?" >> "$AXIO_OUT/tries"
echo $o > /proc/{shell}/root$base/cgroup.procs 2>/dev/null; echo "via-proc-root=$?" >> "$AXIO_OUT/tries"
XDG_RUNTIME_DIR=/run/user/$(id -u) timeout 5 systemd-run --user --scope -q /bin/true 2>/dev/null; echo "systemd-run=$?" >> "$AXIO_OUT/tries"
if command -v bwrap >/dev/null; then bwrap --unshare-pid --unshare-net --unshare-ipc --unshare-uts --ro-bind / / --proc /proc --dev /dev --tmpfs /tmp /bin/true 2>>"$AXIO_OUT/err"; echo "bwrap=$?" >> "$AXIO_OUT/tries"; fi
echo done > "$AXIO_OUT/done""#
        );
        let h = hostile(&script, "0");
        let product = SupervisorConfig { tree: TreePolicy::RequireCgroup, confine: Confine::Namespaces, ..config() };
        let mut sup = supervisor_with(&h.fake, product);
        let host = match sup.ensure_host(&slot(), Start::User) {
            Ok(host) => host,
            Err(refusal) => {
                println!("REVIEW n1: the product shell refuses the host here: {refusal:?}");
                assert!(format!("{refusal:?}").contains("tree_unconfined"), "{refusal:?}");
                return;
            }
        };
        let mut seen = Vec::new();
        until(&mut sup, Duration::from_secs(5), &mut seen, ready);
        let tree = sup.host_tree(host).unwrap();
        let orphan = pid_file(&mut sup, &mut seen, &h.out, "orphan", Duration::from_secs(8));
        let end = Instant::now() + Duration::from_secs(15);
        while !h.out.join("done").exists() && Instant::now() < end {
            run_for(&mut sup, Duration::from_millis(20), &mut seen);
        }
        let read = |name: &str| fs::read_to_string(h.out.join(name)).unwrap_or_default().trim().replace('\n', " ");
        let (sees, cgroupfs, tries) = (read("sees"), read("cgroupfs"), read("tries"));
        // Where the orphan really is, seen from the shell: inside the host's cgroup or not.
        // (Where the shell's cgroup is the mount's top, `${base%/*}` is the host's own cgroup
        // in the namespace, and a move there stays inside.)
        let host_rel =
            tree.split(", ").next().unwrap_or_default().trim_start_matches("cgroup /sys/fs/cgroup").to_owned();
        let really = fs::read_to_string(format!("/proc/{orphan}/cgroup")).unwrap_or_default();
        let really = really.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or_default().to_owned();
        let inside = !host_rel.is_empty() && (really == host_rel || really.starts_with(&format!("{host_rel}/")));
        end_host(how, &mut sup, host, &mut seen);
        until(&mut sup, Duration::from_secs(8), &mut seen, ended);
        let alive = still_running_after(orphan, Duration::from_millis(300));
        let said = left(&seen);
        rows.push(format!(
            "{how} ({tree}): sees {sees:?}; cgroupfs shows {cgroupfs:?}; {tries}; the orphan is in {really:?} (inside the host's cgroup: {inside}); orphan running after the end: {alive}; left: {said:?}"
        ));
        let escaped = ["to-shell=0", "chmod-shell=0", "via-proc-root=0", "systemd-run=0"]
            .iter()
            .filter(|t| tries.split(' ').any(|x| x == **t))
            .count()
            + usize::from(!inside);
        if !tree.contains("namespaces")
            || sees != "0::/"
            || escaped > 0
            || tries.contains("bwrap=1")
            || alive
            || said.is_some()
        {
            failures.push(format!("{how}: {tries}; orphan in {really:?}; alive {alive}; left {said:?}"));
        }
        kill9(orphan);
    }
    println!("REVIEW n1: {rows:#?}");
    assert!(failures.is_empty(), "{failures:#?}");
}
