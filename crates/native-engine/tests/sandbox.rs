//! The kernel's sandbox verdict, including the answer about a pid that is gone.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use native_engine::sandbox::{self, linux, Mark};

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap())
}

#[test]
fn an_unsandboxed_process_a_zombie_and_a_reaped_pid_are_never_sandboxed() {
    let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = child.id() as i32;
    let mark = Mark::of(pid);
    let live = sandbox::verdict(pid, mark, &home());
    assert!(live.is_err(), "{live:?}");
    child.kill().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    // Killed, not reaped: a zombie.
    let zombie = sandbox::verdict(pid, mark, &home());
    assert!(zombie.is_err(), "zombie: {zombie:?}");
    child.wait().unwrap();
    let gone = sandbox::verdict(pid, mark, &home());
    assert!(gone.is_err(), "reaped: {gone:?}");
    assert!(sandbox::verdict(0, Mark::default(), &home()).is_err());
    assert!(sandbox::verdict(-1, Mark::default(), &home()).is_err());
}

/// A process under a profile that refuses the home folder: sandboxed while it lives, and not
/// once it is killed (the kernel then answers 1 to every question).
#[cfg(target_os = "macos")]
#[test]
fn a_sandboxed_process_is_sandboxed_until_it_is_gone() {
    let profile = format!("(version 1)(allow default)(deny file-read-data (subpath \"{}\"))", home().display());
    let mut child = Command::new("/usr/bin/sandbox-exec")
        .args(["-p", &profile, "/bin/sleep", "30"])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    std::thread::sleep(Duration::from_millis(300));
    let verdict = sandbox::verdict(pid, Mark::of(pid), &home());
    assert!(verdict.is_ok(), "{verdict:?}");
    // A profile that does not refuse the home folder is not the one the shell requires.
    let verdict = sandbox::verdict(pid, Mark::of(pid), std::path::Path::new("/System/Library"));
    assert_eq!(verdict.map(|_| ()), Err("home_readable"));
    child.kill().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(sandbox::verdict(pid, Mark::default(), &home()).map(|_| ()), Err("no_answer"), "zombie");
    child.wait().unwrap();
    assert!(sandbox::verdict(pid, Mark::default(), &home()).is_err(), "reaped");
}

/// A process in seccomp strict mode with no_new_privs: sandboxed while it lives; not once
/// it is a zombie, reaped, or another process under its pid.
#[cfg(target_os = "linux")]
#[test]
fn a_sandboxed_process_is_sandboxed_until_it_is_gone() {
    let script = "import ctypes,os; l=ctypes.CDLL(None); l.prctl(38,1,0,0,0); l.prctl(22,1,0,0,0); os.read(0,1)";
    let mut child = Command::new("/usr/bin/python3").args(["-c", script]).stdin(Stdio::piped()).spawn().unwrap();
    let pid = child.id() as i32;
    let mark = Mark::of(pid);
    let mut verdict = Err("not yet");
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(50));
        verdict = sandbox::verdict(pid, mark, &home());
        if verdict.is_ok() {
            break;
        }
    }
    assert!(verdict.is_ok(), "{verdict:?}");
    // Another start time is another process.
    let other = Mark { start_ticks: mark.start_ticks.map(|t| t + 1) };
    assert_eq!(sandbox::verdict(pid, other, &home()), Err("not_the_spawned_process"));
    child.kill().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(sandbox::verdict(pid, mark, &home()), Err("gone"), "zombie");
    child.wait().unwrap();
    assert!(sandbox::verdict(pid, mark, &home()).is_err(), "reaped");
}

/// Review finding 6 (`rv6`, inverted): `Seccomp` and `NoNewPrivs` belong to a thread. A
/// host whose main thread installed a filter after another thread started has that thread
/// unconfined; the verdict asks about every thread and says no. When every thread is
/// confined (the worker starts after the filter and inherits it), it says yes.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn the_linux_verdict_asks_about_every_thread() {
    use std::io::{BufRead, BufReader};
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/unconfined_thread.py");
    for (mode, sandboxed) in [("before", false), ("after", true)] {
        let mut child = Command::new("/usr/bin/python3")
            .arg(&script)
            .arg(mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mark = Mark::of(pid);
        let mut report = Vec::new();
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            let done = line.starts_with("worker:");
            report.push(line);
            if done {
                break;
            }
        }
        let verdict = sandbox::verdict(pid, mark, &home());
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("{mode}: {report:?} -> {verdict:?}");
        assert_eq!(linux::threads(pid), None, "reaped");
        if sandboxed {
            assert!(verdict.as_ref().is_ok_and(|e| e.summary.contains("all 2 threads")), "{mode}: {verdict:?}");
        } else {
            assert!(report.iter().any(|l| l.starts_with("worker:") && l.contains("Seccomp 0")), "{report:?}");
            assert_eq!(verdict.map(|_| ()), Err("no_profile"), "{mode}");
        }
    }
}

#[test]
fn proc_parsers_take_only_what_the_kernel_writes() {
    let stat = "1234 (a (b) c) S 1 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 100";
    assert_eq!(linux::parse_stat(stat), Some(('S', 987654)));
    assert_eq!(linux::parse_stat("garbage"), None);
    let status = "Name:\tx\nNoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t1\n";
    assert_eq!(linux::confinement(status), Some((2, true)));
    assert_eq!(linux::confinement("NoNewPrivs:\t1\nSeccomp:\t0\n"), Some((0, true)));
    assert_eq!(linux::confinement("NoNewPrivs:\t1\n"), None);
    assert_eq!(linux::confinement("NoNewPrivs:\t1\nSeccomp:\t3\n"), None);
    assert_eq!(linux::confinement("NoNewPrivs:\t1\nSeccomp:\t2\nSeccomp:\t0\n"), None);
}
