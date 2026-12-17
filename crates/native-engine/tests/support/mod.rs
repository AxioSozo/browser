//! Shared test support: a pinned fake host, a supervisor with short deadlines, and a loop
//! that polls until a condition holds.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::Presentation;
use native_engine::supervisor::write_pin;
use native_engine::{HostSpec, SlotKey, Supervisor, SupervisorConfig, SupervisorEvent};
use serde_json::Value;

pub const FAKE: &str = env!("CARGO_BIN_EXE_axio-fake-host");

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh directory under the system's temporary directory, canonical.
pub fn scratch(what: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("axio-ne-{}-{}-{n}", std::process::id(), what));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

/// One copy of the fake host per test process, in a directory of its own (the pin's root).
pub fn fake_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let dir = scratch("fake-root");
        fs::copy(FAKE, dir.join("axio-fake-host")).unwrap();
        dir
    })
}

pub struct Fake {
    pub dir: PathBuf,
    pub pin: PathBuf,
    pub profile: PathBuf,
    pub log: PathBuf,
}

pub fn default_profile_files() -> ProfileFiles {
    ProfileFiles {
        remove: vec!["prefs.js".into()],
        write: [("user.js".to_owned(), "// written by the shell\n".to_owned())].into_iter().collect(),
    }
}

/// A pin of the fake host with these extra arguments.
pub fn fake(scenario: &str, extra: &[&str]) -> Fake {
    fake_with(scenario, extra, Variant::Test)
}

pub fn fake_with(scenario: &str, extra: &[&str], variant: Variant) -> Fake {
    let dir = scratch(scenario);
    let pin = dir.join("pin.json");
    let mut arguments = vec!["--scenario", scenario, "--heartbeat-ms", "100"];
    arguments.extend_from_slice(extra);
    write_pin(
        &pin,
        "fake",
        variant,
        "fake-1",
        &[fake_root().to_path_buf()],
        (0, "axio-fake-host"),
        &arguments,
        &[("AXIO_FAKE", "1")],
        &default_profile_files(),
    )
    .unwrap();
    Fake { profile: dir.join("profile"), log: dir.join("host.log"), pin, dir }
}

pub fn slot() -> SlotKey {
    SlotKey { engine: "fake".into(), identity: 1 }
}

pub fn config() -> SupervisorConfig {
    SupervisorConfig {
        hello_deadline: Duration::from_millis(1500),
        quiet_notice: Duration::from_millis(600),
        quiet_kill: Duration::from_millis(1500),
        reap_deadline: Duration::from_secs(2),
        stop_grace: Duration::from_millis(500),
        allow_test_hosts: true,
        // The development policies (the tests run debug builds): a cgroup where one can be
        // made, else the fallback; namespaces, else Landlock, else none.
        tree: native_engine::TreePolicy::Cgroup,
        confine: native_engine::Confine::Best,
        ..SupervisorConfig::default()
    }
}

pub fn spec(fake: &Fake) -> HostSpec {
    HostSpec {
        pin: fake.pin.clone(),
        profile: fake.profile.clone(),
        require_sandbox: false,
        presentation: Presentation::Frames,
        log: Some(fake.log.clone()),
    }
}

pub fn supervisor(fake: &Fake) -> Supervisor {
    supervisor_with(fake, config())
}

pub fn supervisor_with(fake: &Fake, config: SupervisorConfig) -> Supervisor {
    let mut sup = Supervisor::new(config);
    sup.configure_slot(slot(), spec(fake));
    sup
}

/// Polls until `done` returns `Some`, collecting every event. Panics after `timeout`.
pub fn until<T>(
    sup: &mut Supervisor,
    timeout: Duration,
    seen: &mut Vec<SupervisorEvent>,
    mut done: impl FnMut(&[SupervisorEvent]) -> Option<T>,
) -> T {
    let end = Instant::now() + timeout;
    loop {
        seen.extend(sup.poll());
        if let Some(value) = done(seen) {
            return value;
        }
        assert!(Instant::now() < end, "timed out; events so far: {:#?}", summary(seen));
        sup.wait(Duration::from_millis(5));
    }
}

/// Polls for `time`, collecting every event.
pub fn run_for(sup: &mut Supervisor, time: Duration, seen: &mut Vec<SupervisorEvent>) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        seen.extend(sup.poll());
        sup.wait(Duration::from_millis(5));
    }
}

pub fn summary(events: &[SupervisorEvent]) -> Vec<String> {
    events
        .iter()
        .map(|e| match e {
            SupervisorEvent::Event { event, .. } => format!("event {}", event.name()),
            other => format!("{other:?}").chars().take(200).collect(),
        })
        .collect()
}

pub fn ready(events: &[SupervisorEvent]) -> Option<()> {
    events.iter().any(|e| matches!(e, SupervisorEvent::Ready { .. })).then_some(())
}

pub fn failed(events: &[SupervisorEvent]) -> Option<(String, native_surface::restart::FailureKind, Option<u64>)> {
    events.iter().find_map(|e| match e {
        SupervisorEvent::Failed { reason, kind, target, .. } => Some((reason.clone(), *kind, *target)),
        _ => None,
    })
}

pub fn reaped(events: &[SupervisorEvent]) -> Option<native_surface::restart::Decision> {
    events.iter().find_map(|e| match e {
        SupervisorEvent::Reaped { decision, .. } => Some(*decision),
        _ => None,
    })
}

/// The JSON lines the fake host wrote to its log.
/// A killed host may leave half a line, which the next host's first line continues: such
/// a line is read from its last complete object.
pub fn log_lines(fake: &Fake) -> Vec<Value> {
    fs::read_to_string(&fake.log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.match_indices('{').find_map(|(at, _)| serde_json::from_str(&line[at..]).ok()))
        .collect()
}

/// The commands the fake host read, by name.
pub fn commands_seen(fake: &Fake) -> Vec<String> {
    log_lines(fake).iter().filter_map(|l| l["cmd"]["cmd"].as_str().map(str::to_owned)).collect()
}

/// Whether a process with this pid exists (as a zombie too).
pub fn alive(pid: i32) -> bool {
    // `kill -0` through the shell, to stay free of unsafe code.
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether `pid` is a running process: not gone and not a zombie (`alive` counts a zombie
/// that its parent has not reaped yet).
pub fn running(pid: i32) -> bool {
    if cfg!(target_os = "linux") {
        return fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next().map(|st| st != "Z")))
            .unwrap_or(false);
    }
    std::process::Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|out| out.status.success() && !String::from_utf8_lossy(&out.stdout).trim_start().starts_with('Z'))
}
