//! The shell over the fake engine host (`axio-fake-host`, built by native-engine: run
//! `cargo test -p native-engine -p native-shell`).
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::Presentation;
use native_engine::supervisor::write_pin;
use native_engine::{Command, HostSpec, SlotKey, SupervisorConfig};
use native_shell::{Shell, ShellConfig, ShellEvent, Tab, TabId};
use serde_json::{json, Value};

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn scratch(what: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("axio-ns-{}-{what}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

/// The fake host next to this test binary (`target/<profile>/axio-fake-host`), copied into
/// a directory of its own: the pin's root.
fn fake_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let exe = std::env::current_exe().unwrap();
        let built = exe.parent().unwrap().parent().unwrap().join("axio-fake-host");
        assert!(built.exists(), "{} is missing: run `cargo test -p native-engine -p native-shell`", built.display());
        let dir = scratch("fake-root");
        fs::copy(&built, dir.join("axio-fake-host")).unwrap();
        dir
    })
}

pub struct Fx {
    pub shell: Shell,
    pub log: PathBuf,
    pub seen: Vec<ShellEvent>,
    /// The scratch directory, the pin and the presentation, for more slots of the same host.
    pub dir: PathBuf,
    pub pin: PathBuf,
    pub presentation: Presentation,
}

/// A slot of the fake host for `identity`, writing to the same log.
pub fn add_slot(shell: &mut Shell, f: &Fx, identity: u32) {
    shell.configure_slot(
        SlotKey { engine: "fake".into(), identity },
        HostSpec {
            pin: f.pin.clone(),
            profile: f.dir.join(format!("profile-{identity}")),
            require_sandbox: false,
            presentation: f.presentation,
            log: Some(f.log.clone()),
        },
    );
}

/// A new shell over the same pin and log as `f` (a restarted shell process).
pub fn shell_like(f: &Fx) -> Shell {
    let mut shell = Shell::new(config());
    add_slot(&mut shell, f, 1);
    shell
}

pub fn slot() -> SlotKey {
    SlotKey { engine: "fake".into(), identity: 1 }
}

pub fn config() -> ShellConfig {
    ShellConfig {
        supervisor: SupervisorConfig {
            hello_deadline: Duration::from_millis(1500),
            quiet_notice: Duration::from_millis(600),
            quiet_kill: Duration::from_millis(1500),
            reap_deadline: Duration::from_secs(2),
            stop_grace: Duration::from_millis(500),
            allow_test_hosts: true,
            // The development tree policies (cgroup or fallback; namespaces, Landlock or none).
            tree: native_engine::TreePolicy::Cgroup,
            confine: native_engine::Confine::Best,
            ..SupervisorConfig::default()
        },
        ..ShellConfig::default()
    }
}

pub fn fx(extra: &[&str], presentation: Presentation) -> Fx {
    fx_with(extra, presentation, config())
}

pub fn fx_with(extra: &[&str], presentation: Presentation, config: ShellConfig) -> Fx {
    let dir = scratch("shell");
    let pin = dir.join("pin.json");
    let mut arguments = vec!["--scenario", "good", "--heartbeat-ms", "100", "--presentation", presentation.name()];
    arguments.extend_from_slice(extra);
    write_pin(
        &pin,
        "fake",
        Variant::Test,
        "fake-1",
        &[fake_root().to_path_buf()],
        (0, "axio-fake-host"),
        &arguments,
        &[],
        &ProfileFiles { remove: vec![], write: Default::default() },
    )
    .unwrap();
    let log = dir.join("host.log");
    let mut shell = Shell::new(config);
    shell.configure_slot(
        slot(),
        HostSpec {
            pin: pin.clone(),
            profile: dir.join("profile"),
            require_sandbox: false,
            presentation,
            log: Some(log.clone()),
        },
    );
    Fx { shell, log, seen: Vec::new(), dir, pin, presentation }
}

impl Fx {
    pub fn tab(&self, tab: TabId) -> &Tab {
        self.shell.tab(tab).unwrap()
    }

    /// Ticks until `done` holds over every event seen so far. Panics after 5 s.
    #[track_caller]
    pub fn until<T>(&mut self, mut done: impl FnMut(&Shell, &[ShellEvent]) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let events = self.shell.tick();
            self.seen.extend(events);
            if let Some(value) = done(&self.shell, &self.seen) {
                return value;
            }
            assert!(Instant::now() < end, "timed out; events: {:#?}", self.seen);
            self.shell.wait(Duration::from_millis(5));
        }
    }

    pub fn run_for(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            let events = self.shell.tick();
            self.seen.extend(events);
            self.shell.wait(Duration::from_millis(5));
        }
    }

    /// Ticks until `tab` committed its `generation`-th document.
    #[track_caller]
    pub fn committed(&mut self, tab: TabId, generation: u64) {
        self.until(|s, _| (s.tab(tab).is_some_and(|t| t.nav.generation() >= generation)).then_some(()));
    }

    pub fn target(&self, tab: TabId) -> u64 {
        self.tab(tab).binding.unwrap().target
    }

    /// Lines the tab's host writes as if its engine sent them.
    pub fn raw(&mut self, tab: TabId, lines: &[Value]) {
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        self.shell.test_command(tab, Command::Test(json!({"raw": text.join("\n")})));
    }

    pub fn log(&self) -> Vec<Value> {
        log_of(&self.log)
    }

    /// Commands the hosts read, in order, with the index of the host (0 the first).
    pub fn commands(&self) -> Vec<(usize, Value)> {
        commands_of(&self.log)
    }

    #[track_caller]
    pub fn wait_for_command(&mut self, what: impl Fn(usize, &Value) -> bool) -> Value {
        let log = self.log.clone();
        self.until(|_, _| commands_of(&log).into_iter().find(|(h, c)| what(*h, c)).map(|(_, c)| c))
    }

    pub fn hosts_started(&self) -> usize {
        self.log().iter().filter(|l| l["start"] == true).count()
    }
}

/// The log's JSON lines. A killed host may leave half a line, which the next host's first
/// line then continues: such a line is read from its last complete object.
pub fn log_of(log: &Path) -> Vec<Value> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.match_indices('{').find_map(|(at, _)| serde_json::from_str(&line[at..]).ok()))
        .collect()
}

pub fn commands_of(log: &Path) -> Vec<(usize, Value)> {
    let mut host = None::<usize>;
    let mut out = Vec::new();
    for line in log_of(log) {
        if line["start"] == true {
            host = Some(host.map_or(0, |h| h + 1));
        } else if line["cmd"].is_object() {
            out.push((host.unwrap_or(0), line["cmd"].clone()));
        }
    }
    out
}
