//! The Gecko remote-layer host (`native/gecko-host-remote`, X3b's harvest: M1 item 4) under
//! the shell's supervisor and this compositor, headless: the host speaks `axio-control/1`,
//! presents through the remote layer (contract §17a), and its windows are concealed. Pages
//! come only from the local test server (`native/gecko-host-remote/tests/server.py`,
//! loopback, names under `.localhost`). Each test prints its numbers as `GKM1 {json}` lines
//! on stderr.
//!
//!   AXIO_ENGINE_APP=<Nightly.app> native/gecko-host-remote/tools/assemble_app.sh test OUT/test
//!   AXIO_ENGINE_APP=<Nightly.app> native/gecko-host-remote/tools/assemble_app.sh product OUT/product
//!   AXIO_GECKO_ENGINE=<Nightly.app> AXIO_GECKO_APPS=OUT \
//!     cargo test -p native-compositor --test gecko_remote -- --ignored --test-threads=1 --nocapture
//!
//! The engine is the patched Firefox of `patches/gecko-host-remote` (README there). Nothing
//! here opens a window on a display, takes focus or sends input: what needs a display is
//! NOT RUN by this suite (`docs/native/findings/m1-gecko-remote.md`).
#![cfg(target_os = "macos")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use native_compositor::scene::Geometry;
use native_compositor::{Compositor, Config};
use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::{NoticeKind, Presentation, RequestDetail, RequestKind};
use native_engine::supervisor::write_pin;
use native_engine::{Command, HostSpec, SlotKey, SupervisorConfig};
use native_shell::{NavCause, Panel, Shell, ShellConfig, ShellEvent, TabId};
use serde_json::{json, Value};

const GEOMETRY: Geometry = Geometry { width: 480, height: 360, scale_120: 120 };

/// The profile's two add-on directories, which a pin for this host replaces by plain files
/// (GeckoHost.sys.mjs, `PROFILE_LOCKS`).
const PROFILE_LOCKS: [&str; 2] = ["extensions", "system-extensions"];

/// Every private symbol the host's Gecko needs (`widget/cocoa/AxioRemoteTarget.mm`,
/// `PrivateAPI::Load`), by the name `AXIO_REMOTE_TARGET_WITHOUT` takes.
const PRIVATE_SYMBOLS: [&str; 13] = [
    "CAContext",
    "+[CAContext contextWithCGSConnection:options:]",
    "-[CAContext contextId]",
    "-[CAContext layer]",
    "-[CAContext setLayer:]",
    "CGSMainConnectionID",
    "NSAccessibilityRemoteUIElement",
    "+[NSAccessibilityRemoteUIElement remoteTokenForLocalUIElement:]",
    "+[NSAccessibilityRemoteUIElement setRemoteUIApp:]",
    "-[NSAccessibilityRemoteUIElement initWithRemoteToken:]",
    "-[NSAccessibilityRemoteUIElement setWindowUIElement:]",
    "-[NSAccessibilityRemoteUIElement setTopLevelUIElement:]",
    "-[ChildView rootCALayer]",
];

extern "C" {
    fn clock_gettime_nsec_np(clock: u32) -> u64;
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
}

fn now_ms() -> f64 {
    const CLOCK_UPTIME_RAW: u32 = 8; // the host's clock too (GeckoHost.sys.mjs, nowMs)
                                     // SAFETY: plain clock read.
    unsafe { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) as f64 / 1e6 }
}

/// `ri_phys_footprint` of one process (bytes): what Activity Monitor calls Memory, the
/// figure X3a (`native/gecko-host/tests/hostlib.py`) sums over the tree. Never RSS.
fn phys_footprint(pid: i32) -> Option<u64> {
    const RUSAGE_INFO_V2: i32 = 2;
    let mut info = [0u64; 64]; // rusage_info_v2: a 16-byte uuid, then 64-bit fields
                               // SAFETY: the buffer is larger than any rusage_info version.
    let ok = unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V2, info.as_mut_ptr()) } == 0;
    ok.then_some(info[9]) // uuid (2 words), user, system, 2 wakeups, pageins, wired, resident, footprint
}

fn report(what: &str, value: Value) {
    eprintln!("GKM1 {}", json!({"test": what, "result": value}));
}

fn sysctl(name: &str) -> String {
    std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", name])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

/// The machine's state next to a measurement, as X3a records it.
fn conditions() -> Value {
    json!({"load": sysctl("vm.loadavg"), "free_memory_percent": sysctl("kern.memorystatus_level"),
           "machine": sysctl("hw.model"), "cpus": sysctl("hw.ncpu")})
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn scratch(what: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("axio-gk-{}-{what}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

fn engine_dir() -> PathBuf {
    PathBuf::from(std::env::var("AXIO_GECKO_ENGINE").expect("AXIO_GECKO_ENGINE: the patched engine bundle (.app)"))
}

fn apps_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("AXIO_GECKO_APPS")
            .expect("AXIO_GECKO_APPS: the folder with assemble_app.sh's test/ and product/"),
    )
}

fn ini_build_id(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines().find_map(|l| l.strip_prefix("BuildID=")).expect("BuildID").trim().to_owned()
}

/// The build id the host reports: Gecko's own and the application's, `-test` for the
/// variant with the test command (`GeckoHost.sys.mjs`, buildId).
fn build_id(engine: &Path, app: &Path, test: bool) -> String {
    let platform = ini_build_id(&engine.join("Contents/Resources/platform.ini"));
    let application = ini_build_id(&app.join("application.ini"));
    format!("gecko-{platform}-{application}{}", if test { "-test" } else { "" })
}

/// The test server, once per run.
struct Server {
    _child: Child,
    /// Closed when this process ends: the server then ends too.
    _stdin: std::process::ChildStdin,
    port: u16,
    https: u16,
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn the_server() -> &'static Server {
    static SERVER: OnceLock<Server> = OnceLock::new();
    SERVER.get_or_init(|| {
        let (port, https) = (free_port(), free_port());
        let dir = scratch("cert");
        // A certificate nothing trusts, for the certificate-error test. Made here, used
        // by this run's server only.
        let made = std::process::Command::new("/usr/bin/openssl")
            .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=a.localhost"])
            .arg("-keyout")
            .arg(dir.join("key.pem"))
            .arg("-out")
            .arg(dir.join("cert.pem"))
            .stderr(Stdio::null())
            .status()
            .expect("openssl");
        assert!(made.success(), "openssl could not make the test certificate");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/gecko-host-remote/tests/server.py");
        let mut child = std::process::Command::new("python3")
            .arg("-I")
            .arg(&script)
            .arg(port.to_string())
            .arg("--https")
            .arg(https.to_string())
            .arg(dir.join("cert.pem"))
            .arg(dir.join("key.pem"))
            .arg("--until-stdin-closes")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("python3 tests/server.py");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert!(line.starts_with("serving"), "server: {line:?}");
        let stdin = child.stdin.take().unwrap();
        Server { _child: child, _stdin: stdin, port, https }
    })
}

fn url(host: &str, path: &str) -> String {
    format!("http://{host}.localhost:{}{path}", the_server().port)
}

/// The server's request log (`/log`), cleared when `clear`.
fn server_log(clear: bool) -> Value {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", the_server().port)).unwrap();
    let path = if clear { "/log?clear" } else { "/log" };
    write!(stream, "GET {path} HTTP/1.1\r\nHost: log.localhost\r\nConnection: close\r\n\r\n").unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    let body = text.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
    serde_json::from_str(body).unwrap_or(Value::Null)
}

/// The log's entries for `path` with `tag`.
fn requests(log: &Value, path: &str, tag: &str) -> Vec<Value> {
    log["requests"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r["path"] == json!(path) && r["tag"] == json!(tag))
        .collect()
}

#[derive(Clone, Debug)]
struct Opts {
    /// `test` or `product`: the assembled application (and the pin's variant).
    build: &'static str,
    allow_test: bool,
    /// Added to the pinned environment.
    env: Vec<(String, String)>,
    /// Another engine bundle than `AXIO_GECKO_ENGINE`.
    engine: Option<PathBuf>,
    /// Another folder of assembled applications than `AXIO_GECKO_APPS`.
    apps: Option<PathBuf>,
    /// Added to the pin's `user.js` (test-only preferences, named where they are used).
    user_js: String,
    /// Plain files the pin writes into the profile where Gecko would read add-ons from
    /// (the host refuses to start without both; `PROFILE_LOCKS`).
    locks: Vec<&'static str>,
    /// Keep this profile directory instead of a new one.
    profile: Option<PathBuf>,
    hello_secs: u64,
}

impl Opts {
    fn test() -> Opts {
        Opts {
            build: "test",
            allow_test: true,
            env: vec![],
            engine: None,
            apps: None,
            user_js: String::new(),
            locks: PROFILE_LOCKS.to_vec(),
            profile: None,
            hello_secs: 30,
        }
    }
}

struct Gk {
    shell: Shell,
    c: Compositor,
    slot: SlotKey,
    dir: PathBuf,
    profile: PathBuf,
    test_dir: PathBuf,
    log: PathBuf,
    events: Vec<(f64, ShellEvent)>,
    /// Start of every refresh (ms), for the ack-order check.
    frames: Vec<(f64, f64)>,
    rid: u64,
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

impl Gk {
    fn new(opts: Opts) -> Gk {
        let dir = scratch("gk");
        let test_dir = dir.join("results");
        fs::create_dir_all(&test_dir).unwrap();
        let engine = opts.engine.clone().unwrap_or_else(engine_dir);
        let app = opts.apps.clone().unwrap_or_else(apps_dir).join(opts.build);
        let content = GEOMETRY.content();
        let view = format!("{}x{}", content.width, content.height);
        let test_dir_text = test_dir.display().to_string();
        let mut env: Vec<(&str, &str)> = vec![
            ("AXIO_GECKO_HOST_CHANNEL_FD", "3"),
            ("AXIO_GECKO_VIEW", &view),
            ("MOZ_APP_NO_DOCK", "1"), // Gecko's own switch: never a Dock application
        ];
        if opts.build == "test" {
            env.push(("AXIO_GECKO_TEST_DIR", &test_dir_text));
        }
        for (name, value) in &opts.env {
            env.push((name, value));
        }
        // The profile's own preference files never outrank the pinned defaults
        // (crates/native-engine/src/profile.rs): removed and written new before every start.
        let mut files = ProfileFiles { remove: vec!["prefs.js".into()], write: Default::default() };
        files.write.insert("user.js".into(), format!("// written by the shell before every start\n{}", opts.user_js));
        // Review b3, finding 5: nothing in the profile names an add-on as enabled already,
        // and there is no directory to drop one into (a directory there stops the start).
        files.remove.extend(["extensions.json".into(), "addonStartup.json.lz4".into()]);
        for name in &opts.locks {
            files.write.insert((*name).into(), String::new());
        }
        let pin = dir.join("pin.json");
        let variant = if opts.build == "test" { Variant::Test } else { Variant::Product };
        write_pin(
            &pin,
            "gecko",
            variant,
            &build_id(&engine, &app, opts.build == "test"),
            &[engine, app],
            (0, "Contents/MacOS/firefox"),
            &["-app", "{root1}/application.ini", "-profile", "{profile}", "-no-remote"],
            &env,
            &files,
        )
        .unwrap();
        let log = dir.join("host.log");
        let config = ShellConfig {
            supervisor: SupervisorConfig {
                hello_deadline: Duration::from_secs(opts.hello_secs),
                allow_test_hosts: opts.allow_test,
                // The Gecko remote-layer host (JavaScript) has no surface channel: no
                // input and no size handshake (contract §17a.1, Gecko gap). With a
                // channel offered it would fail `connect_timeout`.
                surface_channels: false,
                ..SupervisorConfig::default()
            },
            ..ShellConfig::default()
        };
        let mut shell = Shell::new(config);
        let slot = SlotKey { engine: "gecko".into(), identity: 1 };
        let profile = opts.profile.clone().unwrap_or_else(|| dir.join("profile"));
        shell.configure_slot(
            slot.clone(),
            HostSpec {
                pin,
                profile: profile.clone(),
                // Gecko's parent process is not sandboxed (as in Firefox). Its content
                // processes are; the host refuses to start when they are not (hello).
                require_sandbox: false,
                presentation: Presentation::RemoteLayer,
                log: Some(log.clone()),
            },
        );
        let backend = native_compositor::mac::CaLayer::new(&GEOMETRY, true).expect("CALayer offscreen backend");
        let c = Compositor::new(Box::new(backend), Config { geometry: GEOMETRY, ..Config::default() }, &mut shell);
        assert!(c.remote_layer().is_ok(), "remote-layer self-test: {:?}", c.remote_layer());
        Gk { shell, c, slot, dir, profile, test_dir, log, events: vec![], frames: vec![], rid: 0 }
    }

    fn step(&mut self) {
        let start = now_ms();
        let events = self.c.frame(&mut self.shell);
        let t = now_ms();
        for e in events {
            self.events.push((t, e));
        }
        self.frames.push((start, t));
    }

    fn pump(&mut self) {
        self.step();
        self.c.wait(Duration::from_millis(4));
        self.shell.wait(Duration::from_millis(4));
    }

    fn run_for(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            self.pump();
        }
    }

    fn try_until<T>(&mut self, secs: f64, mut done: impl FnMut(&Gk) -> Option<T>) -> Option<T> {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        loop {
            self.pump();
            if let Some(v) = done(self) {
                return Some(v);
            }
            if Instant::now() >= end {
                return None;
            }
        }
    }

    #[track_caller]
    fn until<T>(&mut self, secs: f64, what: &str, done: impl FnMut(&Gk) -> Option<T>) -> T {
        match self.try_until(secs, done) {
            Some(v) => v,
            None => panic!("timed out: {what}\n{}", self.diagnostics()),
        }
    }

    fn host_log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn diagnostics(&self) -> String {
        let tabs: Vec<_> = self
            .shell
            .tabs()
            .map(|t| {
                (t.id, t.binding, t.cover.covered(), t.panel.clone(), t.nav.url().to_owned(), t.nav.host_generation())
            })
            .collect();
        let log = self.host_log();
        let tail: Vec<&str> = log.lines().rev().take(40).collect();
        format!(
            "events: {:?}\ntabs: {:?}\nerrors: {:?}\nhost log (newest first): {:#?}",
            self.events.iter().rev().take(20).collect::<Vec<_>>(),
            tabs,
            self.c.errors(),
            tail
        )
    }

    fn target(&self, tab: TabId) -> u64 {
        self.shell.tab(tab).and_then(|t| t.binding).map(|b| b.target).unwrap_or(0)
    }

    /// The id of the tab's published layer tree (0: none yet).
    fn context(&self, tab: TabId) -> u32 {
        self.shell.tab(tab).and_then(|t| t.layer.as_ref()).map(|l| l.context_id).unwrap_or(0)
    }

    fn host_pid(&self, tab: TabId) -> i32 {
        let host = self.shell.tab(tab).and_then(|t| t.binding).unwrap().host;
        self.shell.supervisor().host_pid(host).unwrap()
    }

    fn open(&mut self, url: &str) -> TabId {
        let tab = self.shell.open_tab(self.slot.clone(), url, NavCause::User, true).unwrap();
        self.c.select(&mut self.shell, tab);
        tab
    }

    fn uncovered_since(&self, tab: TabId, from: usize) -> Option<f64> {
        self.events[from..]
            .iter()
            .find_map(|(t, e)| matches!(e, ShellEvent::Uncovered { tab: x } if *x == tab).then_some(*t))
    }

    fn committed_since(&self, tab: TabId, from: usize) -> Option<(f64, u64)> {
        self.events[from..].iter().find_map(|(t, e)| match e {
            ShellEvent::Committed { tab: x, generation } if *x == tab => Some((*t, *generation)),
            _ => None,
        })
    }

    fn failed_since(&self, from: usize) -> Option<(f64, String)> {
        self.events[from..].iter().find_map(|(t, e)| match e {
            ShellEvent::HostFailed { reason, .. } => Some((*t, reason.clone())),
            _ => None,
        })
    }

    fn fault_since(&self, tab: TabId, from: usize) -> Option<String> {
        self.events[from..].iter().find_map(|(_, e)| match e {
            ShellEvent::TabFault { tab: x, reason } if *x == tab => Some(reason.clone()),
            _ => None,
        })
    }

    fn ready_since(&self, from: usize) -> Option<f64> {
        self.events[from..].iter().find_map(|(t, e)| matches!(e, ShellEvent::HostReady { .. }).then_some(*t))
    }

    /// Open and wait until shown uncovered: (tab, open → uncover ms).
    fn open_shown(&mut self, url: &str) -> (TabId, f64) {
        let from = self.events.len();
        let t0 = now_ms();
        let tab = self.open(url);
        let t = self.until(60.0, "first uncover", |w| w.uncovered_since(tab, from));
        (tab, t - t0)
    }

    /// Navigate and wait for the uncover of a commit of `expect` (a prefix of the address).
    fn go(&mut self, tab: TabId, to: &str, cause: NavCause) -> f64 {
        let from = self.events.len();
        let t0 = now_ms();
        self.shell.navigate(tab, to, cause).unwrap();
        let (t_commit, _) = self.until(30.0, "commit", |w| {
            w.committed_since(tab, from).filter(|_| w.shell.tab(tab).unwrap().nav.url() == to)
        });
        let t = self.until(30.0, "uncover after commit", |w| {
            w.events[from..].iter().find_map(|(t, e)| {
                matches!(e, ShellEvent::Uncovered { tab: x } if *x == tab && *t >= t_commit).then_some(*t)
            })
        });
        t - t0
    }

    // ---- test commands (answers in the results file) ----

    fn send_op(&mut self, tab: TabId, mut op: Value) -> u64 {
        self.rid += 1;
        op["rid"] = json!(self.rid);
        if op.get("target").is_none() {
            op["target"] = json!(self.target(tab));
        }
        self.shell.test_command(tab, Command::Test(op));
        self.rid
    }

    fn result(&self, rid: u64) -> Option<Value> {
        let text = fs::read_to_string(self.test_dir.join("results.jsonl")).ok()?;
        text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| v["rid"] == json!(rid))
    }

    #[track_caller]
    fn op(&mut self, tab: TabId, op: Value) -> Value {
        let rid = self.send_op(tab, op.clone());
        self.until(20.0, &format!("result of {op}"), |w| w.result(rid))
    }

    fn state(&mut self, tab: TabId) -> Value {
        self.op(tab, json!({"op": "state"}))["state"].clone()
    }

    /// Every process of the host: (pid, kind).
    fn processes(&mut self, tab: TabId) -> Vec<(i32, String)> {
        let p = self.op(tab, json!({"op": "processes"}));
        let p = &p["processes"];
        let mut all = vec![(p["host"].as_i64().unwrap_or(0) as i32, "parent".to_owned())];
        for c in p["children"].as_array().cloned().unwrap_or_default() {
            all.push((c["pid"].as_i64().unwrap_or(0) as i32, c["type"].as_str().unwrap_or("?").to_owned()));
        }
        all.retain(|p| p.0 > 0);
        all
    }

    /// `axio-gecko <kind> target=T gen=G at=MS` lines of the host's log: (target, gen) → at.
    fn host_times(&self, kind: &str) -> BTreeMap<(u64, u64), f64> {
        let mut out = BTreeMap::new();
        let prefix = format!("axio-gecko {kind} ");
        for line in self.host_log().lines() {
            let Some(rest) = line.strip_prefix(&prefix) else {
                continue;
            };
            let field = |name: &str| rest.split(' ').find_map(|kv| kv.strip_prefix(name)).unwrap_or("");
            if let (Ok(target), Ok(gen), Ok(at)) =
                (field("target=").parse(), field("gen=").parse(), field("at=").parse())
            {
                out.insert((target, gen), at);
            }
        }
        out
    }

    fn hello_line(&self) -> String {
        self.host_log().lines().rfind(|l| l.starts_with("axio-gecko hello")).unwrap_or("").to_owned()
    }

    fn hello_field(&self, name: &str) -> Option<f64> {
        self.hello_line().split(' ').find_map(|kv| kv.strip_prefix(name)).and_then(|v| v.parse().ok())
    }

    /// Stop every host and wait until none is left.
    fn stop(&mut self) {
        let tabs: Vec<TabId> = self.shell.tabs().map(|t| t.id).collect();
        for tab in tabs {
            self.shell.close_tab(tab);
        }
        self.shell.stop_idle_hosts();
        let end = Instant::now() + Duration::from_secs(10);
        while !self.shell.supervisor().hosts().is_empty() && Instant::now() < end {
            self.shell.tick();
            self.shell.wait(Duration::from_millis(10));
        }
    }
}

impl Drop for Gk {
    fn drop(&mut self) {
        self.stop();
        if std::env::var("AXIO_GK_KEEP").is_err() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}

fn spread(values: &mut [f64]) -> Value {
    values.sort_by(f64::total_cmp);
    json!({"n": values.len(), "min": values.first(), "median": values.get(values.len() / 2), "max": values.last()})
}

// ---- the port: the host on the supervisor and the compositor ----

#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn smoke_the_host_presents_through_the_remote_layer() {
    let mut w = Gk::new(Opts::test());
    let (tab, open_ms) = w.open_shown(&url("a", "/color?c=ff0000"));
    let t = w.shell.tab(tab).unwrap();
    let layer = t.layer.clone().expect("no layer event");
    assert!(layer.context_id != 0);
    assert_eq!((layer.width, layer.height), (480.0, 320.0));
    assert_eq!(t.nav.url(), url("a", "/color?c=ff0000"));
    assert_eq!(w.c.last_report().and_then(|r| r.remote), Some(layer.context_id), "the scene names no remote context");
    let state = w.state(tab);
    assert_eq!(state["held"], json!(false), "{state}");
    assert_eq!(state["remote_type"].as_str().map(|s| s.starts_with("web")), Some(true), "{state}");
    let processes = w.processes(tab);
    assert!(processes.iter().any(|p| p.1 == "web" || p.1.starts_with("web")), "{processes:?}");
    let hello = w.hello_line();
    report(
        "smoke",
        json!({"open_to_uncover_ms": open_ms, "layer": format!("{layer:?}"), "processes": processes, "hello": hello,
               "conditions": conditions()}),
    );
}

/// Contract §17a items 1 and 2: the tree is hidden from the host's commit until the shell's
/// `commit_ack`, and `first_paint` follows both.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn navigations_hold_until_ack_and_first_paint_follows() {
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let target = w.target(tab);
    let colours = ["00ff00", "0000ff", "ffff00", "00ffff", "ff00ff", "808080"];
    let mut rows = vec![];
    for (i, colour) in colours.iter().enumerate() {
        // Same site and another site in turn: the same and another content process.
        let to = url(if i % 2 == 0 { "b" } else { "a" }, &format!("/color?c={colour}"));
        let from = w.events.len();
        let frames_from = w.frames.len();
        let gen_before = w.shell.tab(tab).unwrap().nav.host_generation();
        let t0 = now_ms();
        w.shell.navigate(tab, &to, NavCause::User).unwrap();
        // While the shell has not heard of the commit, it has sent no ack: the host holds.
        let (t_commit, _) = w.until(30.0, "commit", |w| w.committed_since(tab, from));
        let t_uncover = w.until(30.0, "uncover", |w| {
            w.events[from..].iter().find_map(|(t, e)| {
                matches!(e, ShellEvent::Uncovered { tab: x } if *x == tab && *t >= t_commit).then_some(*t)
            })
        });
        let gen = w.shell.tab(tab).unwrap().nav.host_generation();
        assert_eq!(gen, gen_before + 1, "one commit per navigation");
        let held_at = w.host_times("commit")[&(target, gen)];
        let shown_at = w.host_times("shown")[&(target, gen)];
        let painted_at = w.host_times("first_paint")[&(target, gen)];
        // The refresh that applied the commit sent commit_ack at its end: its start bounds it.
        let ack_frame = w.frames[frames_from..].iter().find(|f| f.1 >= t_commit).map(|f| f.0).unwrap();
        assert!(held_at <= shown_at, "shown before its commit: {held_at} {shown_at}");
        assert!(shown_at >= ack_frame - 1.0, "shown at {shown_at}, before the ack's refresh began at {ack_frame}");
        assert!(painted_at >= shown_at, "first_paint at {painted_at} while held until {shown_at}");
        assert!(t_uncover >= painted_at, "uncovered at {t_uncover}, first_paint at {painted_at}");
        assert_eq!(w.shell.tab(tab).unwrap().nav.url(), to);
        rows.push(json!({"navigate_to_commit_ms": t_commit - t0, "held_ms": shown_at - held_at,
                         "commit_to_first_paint_ms": painted_at - held_at, "navigate_to_uncover_ms": t_uncover - t0}));
    }
    let state = w.state(tab);
    assert_eq!(state["held"], json!(false));
    let mut held: Vec<f64> = rows.iter().map(|r| r["held_ms"].as_f64().unwrap()).collect();
    let mut uncover: Vec<f64> = rows.iter().map(|r| r["navigate_to_uncover_ms"].as_f64().unwrap()).collect();
    report(
        "hold_and_ack",
        json!({"held_ms": spread(&mut held), "navigate_to_uncover_ms": spread(&mut uncover), "rows": rows, "conditions": conditions()}),
    );
}

/// One host serves every tab of its identity: each target has its own window and context;
/// a closed target's window serves the next one, held, and never shows the page it had.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn several_targets_in_one_host_and_a_window_is_reused_held() {
    let mut w = Gk::new(Opts::test());
    let (a, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let (b, second_ms) = w.open_shown(&url("b", "/color?c=00ff00"));
    assert_eq!(w.host_pid(a), w.host_pid(b), "one host per slot");
    let (ca, cb) = (w.context(a), w.context(b));
    assert_ne!(ca, cb, "two targets, two published trees");
    let host = w.op(b, json!({"op": "host"}));
    assert_eq!((host["windows"].as_u64(), host["targets"].as_u64()), (Some(2), Some(2)), "{host}");
    // `a` is hidden now (b is selected): it stays loaded.
    let sa = w.state(a);
    assert_eq!((sa["visible"].clone(), sa["gen"].clone()), (json!(false), json!(1)), "{sa}");
    w.shell.close_tab(a);
    w.run_for(200);
    let from = w.events.len();
    let c = w.open(&url("c", "/color?c=0000ff"));
    // From its create to its commit_ack the reused tree shows nothing.
    let early = w.state(c);
    w.until(30.0, "third tab", |w| w.uncovered_since(c, from));
    let cc = w.context(c);
    assert_eq!(cc, ca, "the closed target's window serves the next target");
    let host = w.op(c, json!({"op": "host"}));
    assert_eq!((host["windows"].as_u64(), host["targets"].as_u64()), (Some(2), Some(2)), "{host}");
    let target = w.target(c);
    assert!(w.host_times("shown")[&(target, 1)] >= w.host_times("commit")[&(target, 1)]);
    report(
        "several_targets",
        json!({"second_tab_open_to_uncover_ms": second_ms, "contexts": [ca, cb, cc], "third_early_state": early}),
    );
}

/// Private macOS APIs must fail closed. Every private symbol the engine
/// needs is taken away in turn (`AXIO_REMOTE_TARGET_WITHOUT`, read by the patched Gecko
/// when it looks the symbols up): the host must end before `hello`, with the name, and
/// leave no process. The shell's own half (CALayerHost, CAContext on its side) is the
/// compositor's self-test (`remote_selftest`, tests/headless.rs).
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn every_private_symbol_fails_closed() {
    let mut rows = vec![];
    for name in PRIVATE_SYMBOLS {
        let mut opts = Opts::test();
        opts.env.push(("AXIO_REMOTE_TARGET_WITHOUT".into(), name.into()));
        let mut w = Gk::new(opts);
        let tab = w.open(&url("a", "/color?c=ff0000"));
        let (_, reason) = w.until(60.0, "the host's refusal", |w| w.failed_since(0));
        w.until(15.0, "reaped", |w| w.shell.supervisor().hosts().is_empty().then_some(()));
        let log = w.host_log();
        assert!(w.ready_since(0).is_none(), "{name}: the engine started");
        // `fatal` before `hello`: the supervisor's reason; the host's own words are in its log.
        assert_eq!(reason, "host_refused_to_start", "{name}");
        assert!(
            log.contains(&format!("fatal 70 private_api_missing: {name}")),
            "{name}: the log does not name it\n{log}"
        );
        let t = w.shell.tab(tab).unwrap();
        assert!(t.layer.is_none() && t.binding.is_none() && t.nav.host_generation() == 0, "{name}: a page was shown");
        assert!(!log.contains("axio-gecko commit"), "{name}: a document committed");
        rows.push(json!({"without": name, "reason": reason}));
    }
    // An engine without the interface this host needs (X3b's own build, before the hold was
    // added to nsIAxioRemoteTarget) is refused the same way, when one is at hand.
    if let Ok(old) = std::env::var("AXIO_GECKO_OLD_ENGINE") {
        let mut opts = Opts::test();
        opts.engine = Some(PathBuf::from(old));
        let mut w = Gk::new(opts);
        w.open(&url("a", "/color?c=ff0000"));
        let (_, reason) = w.until(60.0, "the host's refusal", |w| w.failed_since(0));
        assert!(w.ready_since(0).is_none() && reason == "host_refused_to_start", "{reason}");
        assert!(w.host_log().contains("fatal 70 private_api_missing"), "{}", w.host_log());
        rows.push(json!({"engine": "without the hold", "reason": reason}));
    }
    report("private_api_fail_closed", json!({"symbols": PRIVATE_SYMBOLS.len(), "rows": rows}));
}

#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn the_pin_decides_what_starts() {
    // A test build where test hosts are not allowed: no start.
    let mut opts = Opts::test();
    opts.allow_test = false;
    let mut w = Gk::new(opts);
    let refused = w.shell.open_tab(w.slot.clone(), &url("a", "/color?c=ff0000"), NavCause::User, true);
    let test_refused = refused.err().map(|r| r.reason()).unwrap_or_default();
    assert!(test_refused.starts_with("pin_mismatch"), "{test_refused}");
    drop(w);
    // One changed byte in a pinned file: no start.
    let copy = scratch("apps");
    let status =
        std::process::Command::new("/bin/cp").arg("-R").arg(apps_dir().join("test")).arg(&copy).status().unwrap();
    assert!(status.success());
    let mut opts = Opts::test();
    opts.apps = Some(copy.clone());
    let mut w = Gk::new(opts);
    let module = copy.join("test/modules/GeckoHost.sys.mjs");
    let mut text = fs::read_to_string(&module).unwrap();
    text.push_str("\n// changed after the pin was made\n");
    fs::write(&module, text).unwrap();
    let refused = w.shell.open_tab(w.slot.clone(), &url("a", "/color?c=ff0000"), NavCause::User, true);
    let changed = refused.err().map(|r| r.reason()).unwrap_or_default();
    assert!(changed.starts_with("pin_"), "{changed}");
    drop(w);
    let _ = fs::remove_dir_all(&copy);
    // The product build: no test hooks in its hello, and a `test` command ends it.
    // (This shell would send one: only a shell that allows test hosts sends `test` at all.)
    let mut opts = Opts::test();
    opts.build = "product";
    let mut w = Gk::new(opts);
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    assert!(w.hello_line().contains("build=gecko-") && !w.hello_line().contains("-test"), "{}", w.hello_line());
    let from = w.events.len();
    w.shell.test_command(tab, Command::Test(json!({"op": "state", "rid": 1})));
    let (_, reason) = w.until(15.0, "the product host refuses a test command", |w| w.failed_since(from));
    report(
        "pin",
        json!({"test_build_refused": test_refused, "changed_file": changed, "product_on_a_test_command": reason}),
    );
}

/// Loads that fail or never become a document, as the shell hears of them.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn failed_loads_end_the_shells_navigation() {
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let mut rows = BTreeMap::new();
    // Nothing listens there: Gecko's own error document, an opaque one.
    let dead = format!("http://a.localhost:{}/", free_port());
    let from = w.events.len();
    w.shell.navigate(tab, &dead, NavCause::User).unwrap();
    w.until(30.0, "error document", |w| w.committed_since(tab, from));
    let t = w.shell.tab(tab).unwrap();
    assert!(
        t.nav.error().is_some() && t.nav.origin() == "null" && !t.nav.secure(),
        "{:?}",
        (t.nav.error(), t.nav.origin())
    );
    assert!(t.nav.pending().is_none(), "the navigation is still pending");
    rows.insert("refused_connection", json!({"error": t.nav.error(), "url": t.nav.url()}));
    // A certificate nothing trusts.
    let bad = format!("https://a.localhost:{}/color?c=00ff00", the_server().https);
    let from = w.events.len();
    w.shell.navigate(tab, &bad, NavCause::User).unwrap();
    w.until(30.0, "certificate error document", |w| w.committed_since(tab, from));
    let t = w.shell.tab(tab).unwrap();
    assert!(t.nav.error().is_some() && t.nav.origin() == "null" && !t.nav.secure());
    assert!(t.nav.pending().is_none());
    rows.insert("untrusted_certificate", json!({"error": t.nav.error(), "url": t.nav.url()}));
    // Back on a page; then an answer that is no document: nothing commits, nothing stays pending.
    w.go(tab, &url("a", "/color?c=0000ff"), NavCause::User);
    let gen = w.shell.tab(tab).unwrap().nav.host_generation();
    let before = w.state(tab);
    w.shell.navigate(tab, &url("a", "/nocontent"), NavCause::User).unwrap();
    w.until(30.0, "the navigation ends", |w| w.shell.tab(tab).unwrap().nav.pending().is_none().then_some(()));
    w.run_for(800);
    let t = w.shell.tab(tab).unwrap();
    assert_eq!((t.nav.host_generation(), t.nav.url()), (gen, url("a", "/color?c=0000ff").as_str()));
    rows.insert("no_content", json!({"failure": format!("{:?}", t.nav.failure())}));
    // And the page it left alone is still that page (re-check 2, problem 1).
    let after = w.state(tab);
    assert_eq!(same_document(&before), same_document(&after), "the 204 replaced the page: {after}");
    assert!(w.failed_since(0).is_none(), "{:?}", w.failed_since(0));
    report("failed_loads", json!(rows));
}

#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn a_dead_content_process_takes_only_its_tab() {
    let mut w = Gk::new(Opts::test());
    let (a, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let (b, _) = w.open_shown(&url("b", "/color?c=00ff00"));
    let victim = w.state(b)["content_pid"].as_i64().unwrap_or(0) as i32;
    let other = w.state(a)["content_pid"].as_i64().unwrap_or(0) as i32;
    assert!(victim > 0 && victim != other, "{victim} {other}");
    let t0 = now_ms();
    // SAFETY: the test's own host's content process.
    unsafe { libc::kill(victim, libc::SIGKILL) };
    let crashed =
        w.until(20.0, "crash panel", |w| (w.shell.tab(b).unwrap().panel == Some(Panel::Crashed)).then_some(now_ms()));
    assert!(w.failed_since(0).is_none(), "the host failed: {:?}", w.failed_since(0));
    assert!(w.shell.tab(a).unwrap().panel.is_none());
    let from = w.events.len();
    let t1 = now_ms();
    w.shell.reload(b, NavCause::User).unwrap();
    let back = w.until(30.0, "reload after the crash", |w| w.uncovered_since(b, from));
    assert_eq!(w.shell.tab(b).unwrap().nav.url(), url("b", "/color?c=00ff00"));
    report("content_crash", json!({"panel_ms": crashed - t0, "reload_to_uncover_ms": back - t1}));
}

/// T3 and memory, recorded the way X3a (`native/gecko-host/tests/start_time.py`,
/// `gates.py` memory) and WebKit (`webkit.rs`, t3) record theirs, so a later comparison is
/// fair: times from just before the shell is asked to open the tab; memory as the summed
/// `phys_footprint` of the host's process tree, idle with one tab.
/// What to hold against T3 and the WebKit helper's "painted and uncovered" is `uncover_ms`
/// (the cover lifted), not `ready_ms`. The memory figure is at scale 1 on this display; X3a's
/// gate ran at scale 2, so the two are not comparable until both run at one scale.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn t3_ready_time_and_memory() {
    let rounds: usize = std::env::var("AXIO_GK_T3_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    let before = conditions();
    let mut rows = vec![];
    let mut memory = vec![];
    for round in 0..rounds {
        // A new profile; started twice on it (the first start creates it, the second is warm).
        let profile = scratch("profile");
        for start in ["new_profile", "warm_profile"] {
            let mut opts = Opts::test();
            opts.profile = Some(profile.clone());
            let mut w = Gk::new(opts);
            let t0 = now_ms();
            let tab = w.open(&url("a", &format!("/color?c=ff0000&round={round}")));
            let uncover = w.until(60.0, "first uncover", |w| w.uncovered_since(tab, 0));
            let ready = w.ready_since(0);
            let commit = w.committed_since(tab, 0).map(|c| c.0);
            let target = w.target(tab);
            let host_commit = w.host_times("commit").get(&(target, 1)).copied();
            let first_paint = w.host_times("first_paint").get(&(target, 1)).copied();
            let hello_at = w.hello_field("at=");
            let mut row = json!({
                "start": start, "round": round,
                "ready_ms": ready.map(|t| t - t0), "host_hello_sent_ms": hello_at.map(|t| t - t0),
                "process_main_ms": w.hello_field("main_ms="), "process_first_window_ms": w.hello_field("first_window_ms="),
                "process_hello_ms": w.hello_field("hello_ms="),
                "host_commit_ms": host_commit.map(|t| t - t0), "shell_commit_ms": commit.map(|t| t - t0),
                "first_paint_ms": first_paint.map(|t| t - t0), "uncover_ms": uncover - t0,
            });
            {
                // Idle with one tab: 10 s to settle, then the median of 5 samples 1 s apart.
                // On both starts: a first start on a new profile holds more in the parent
                // than a warm one (review of the harvest, finding 5: 292 against 235 MB).
                w.run_for(10_000);
                let processes = w.processes(tab);
                let mut totals = vec![];
                let mut last = vec![];
                for _ in 0..5 {
                    w.run_for(1000);
                    last =
                        processes.iter().map(|(pid, kind)| (kind.clone(), phys_footprint(*pid).unwrap_or(0))).collect();
                    totals.push(last.iter().map(|p| p.1 as f64).sum::<f64>());
                }
                let total = median(&mut totals).unwrap_or(0.0);
                row["idle_footprint_mb"] = json!((total / 1048576.0 * 10.0).round() / 10.0);
                row["processes"] = json!(last
                    .iter()
                    .map(|(k, b)| json!([k, (*b as f64 / 1048576.0 * 10.0).round() / 10.0]))
                    .collect::<Vec<_>>());
                memory.push((start, total / 1048576.0));
            }
            // Gone again: quit sent → no process of the tree left.
            let pids: Vec<i32> = w.processes(tab).into_iter().map(|p| p.0).collect();
            let t_close = now_ms();
            w.shell.close_tab(tab);
            w.shell.stop_idle_hosts();
            let zero = w.try_until(30.0, |w| {
                (w.shell.supervisor().hosts().is_empty() && pids.iter().all(|p| !alive(*p))).then_some(now_ms())
            });
            row["to_zero_ms"] = json!(zero.map(|z| z - t_close));
            row["left"] = json!(pids.iter().filter(|p| alive(**p)).count());
            rows.push(row);
        }
        let _ = fs::remove_dir_all(&profile);
    }
    let pick = |start: &str, key: &str| -> Vec<f64> {
        rows.iter().filter(|r| r["start"] == json!(start)).filter_map(|r| r[key].as_f64()).collect()
    };
    let mut summary = serde_json::Map::new();
    for start in ["new_profile", "warm_profile"] {
        for key in ["ready_ms", "process_hello_ms", "host_commit_ms", "first_paint_ms", "uncover_ms", "to_zero_ms"] {
            summary.insert(format!("{start}.{key}"), spread(&mut pick(start, key)));
        }
    }
    for start in ["new_profile", "warm_profile"] {
        let mut of: Vec<f64> = memory.iter().filter(|m| m.0 == start).map(|m| m.1).collect();
        summary.insert(format!("{start}.idle_footprint_mb"), spread(&mut of));
    }
    assert!(rows.iter().all(|r| r["left"] == json!(0)), "processes left after quit");
    report(
        "t3_memory",
        json!({"summary": summary, "rows": rows, "before": before, "after": conditions(),
               "view": "480x320 points", "page": "local /color page, one tab",
               "memory": "summed phys_footprint of the host's process tree (parent, content, helpers), median of 5 samples after 10 s idle",
               "times_from": "just before Shell::open_tab (pin check and spawn included)"}),
    );
}

// ---- fix 1: page-driven floods (X3b review b3, finding 1, and Open 1) ----

/// Finding 1: documents that each spend Gecko's allowance of history changes on long
/// addresses and then navigate on. The engine must outlive it, the tab must stay a tab,
/// and another tab of the same host must still commit.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn fix1_a_flood_of_documents_and_addresses_does_not_end_the_engine() {
    let seconds: u64 = std::env::var("AXIO_GK_FLOOD_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
    let mut w = Gk::new(Opts::test());
    let (quiet, _) = w.open_shown(&url("b", "/color?c=00ff00"));
    server_log(true);
    let from = w.events.len();
    let flood = w.open(&url("a", "/docs/start?n=0"));
    let host = w.shell.tab(quiet).unwrap().binding.unwrap().host;
    let before = w.shell.supervisor().counters(host);
    let mut backlog_max = 0u64;
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut failed = None;
    while Instant::now() < end && failed.is_none() {
        w.run_for(1000);
        failed = w.failed_since(from);
        if failed.is_none() {
            let rid = w.send_op(quiet, json!({"op": "host"}));
            if let Some(answer) = w.try_until(5.0, |w| w.result(rid)) {
                backlog_max = backlog_max.max(answer["backlog"].as_u64().unwrap_or(0));
            }
        }
    }
    let docs = server_log(false)["docs"].as_u64().unwrap_or(0);
    let after = w.shell.supervisor().counters(host);
    let generations = w.shell.tab(flood).map(|t| t.nav.host_generation()).unwrap_or(0);
    report(
        "fix1_docs_flood",
        json!({"seconds": seconds, "documents_served": docs, "documents_per_second": docs as f64 / seconds as f64,
               "host_failed": failed.as_ref().map(|f| f.1.clone()), "flood_tab_generations": generations,
               "host_backlog_max_bytes": backlog_max, "counters_before": format!("{before:?}"), "counters_after": format!("{after:?}"),
               "conditions": conditions()}),
    );
    assert!(failed.is_none(), "the flood ended the engine: {failed:?}");
    assert!(docs >= 2 * seconds, "the page did not flood: {docs} documents in {seconds} s");
    assert!(backlog_max < 1 << 20, "the host queued {backlog_max} bytes for the shell");
    // The other tab of the same host still navigates, and so does the flooding one.
    w.c.select(&mut w.shell, quiet);
    let other = w.go(quiet, &url("b", "/color?c=0000ff"), NavCause::User);
    w.c.select(&mut w.shell, flood);
    let out = w.go(flood, &url("a", "/color?c=ffffff"), NavCause::User);
    report(
        "fix1_docs_flood_after",
        json!({"other_tab_navigate_to_uncover_ms": other, "flood_tab_navigate_to_uncover_ms": out}),
    );
}

/// Open 1: a page that keeps Gecko's history-change counter full made the shell's next
/// navigation in that tab do nothing (no request, no commit, no answer).
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn fix1_the_shell_navigates_a_tab_whose_page_floods_its_history() {
    let mut rows = BTreeMap::new();
    for mode in ["pushstate", "hash", "replace"] {
        let mut w = Gk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", &format!("/flood?mode={mode}")));
        w.run_for(1500); // the counter is full after the first burst
        let to = url("a", &format!("/color?c=ff0000&after={mode}"));
        let from = w.events.len();
        let t0 = now_ms();
        w.shell.navigate(tab, &to, NavCause::User).unwrap();
        let done = w.try_until(20.0, |w| {
            w.committed_since(tab, from).filter(|_| w.shell.tab(tab).unwrap().nav.url() == to).map(|c| c.0)
        });
        let state = w.state(tab);
        rows.insert(
            mode,
            json!({"navigated": done.is_some(), "navigate_to_commit_ms": done.map(|t| t - t0),
                   "dropped_and_retried": state["counts"]["navigation_dropped"], "pending_at_shell": w.shell.tab(tab).unwrap().nav.pending().is_some(),
                   "url": w.shell.tab(tab).unwrap().nav.url()}),
        );
        assert!(w.failed_since(0).is_none(), "{mode}: {:?}", w.failed_since(0));
    }
    report("fix1_history_flood_then_navigate", json!(rows));
    for (mode, row) in &rows {
        assert_eq!(row["navigated"], json!(true), "{mode}: the shell's navigation did nothing: {row}");
    }
}

// ---- fix 2: the restart limit and reaping (X3b review b3, finding 2) ----

/// A crash loop slower than any rate window: the engine dies, an agent brings it back, 35 s
/// apart (X3b's own limit counted restarts in a sliding 60 s window, which this loop never
/// fills). Strikes (§15.2) end it after three; only the user's reload starts it again.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS); about 3 minutes"]
fn fix2_a_slow_crash_loop_reaches_the_restart_limit() {
    let gap: u64 = std::env::var("AXIO_GK_LOOP_GAP_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(35);
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let t0 = now_ms();
    let mut starts = vec![];
    let mut left = vec![];
    let refusal = loop {
        let pids: Vec<i32> = w.processes(tab).into_iter().map(|p| p.0).collect();
        w.send_op(tab, json!({"op": "die", "code": 9}));
        w.until(20.0, "the dead host is reaped", |w| {
            (w.shell.tab(tab).unwrap().binding.is_none() && w.shell.supervisor().hosts().is_empty()).then_some(())
        });
        // Reaped means the whole tree: no content or helper process outlives the host.
        let gone = w.try_until(10.0, |_| pids.iter().all(|p| !alive(*p)).then_some(()));
        left.push(if gone.is_some() { 0 } else { pids.iter().filter(|p| alive(**p)).count() });
        w.run_for(gap * 1000);
        let from = w.events.len();
        match w.shell.navigate(tab, &url("a", &format!("/color?c=00ff00&n={}", starts.len())), NavCause::Agent) {
            Ok(()) => {
                assert!(starts.len() < 3, "an agent restarted the engine a fourth time");
                w.until(60.0, "the agent's load", |w| w.uncovered_since(tab, from));
                starts.push(now_ms() - t0);
            }
            Err(refusal) => break refusal.reason(),
        }
    };
    assert_eq!(refusal, "restart_limit");
    assert_eq!(starts.len(), 3);
    assert_eq!(w.shell.tab(tab).unwrap().panel, Some(Panel::RestartLimit));
    assert_eq!(w.shell.supervisor().slot(&w.slot).unwrap().strikes, 3);
    assert!(left.iter().all(|n| *n == 0), "processes outlived their host: {left:?}");
    let from = w.events.len();
    w.shell.reload(tab, NavCause::User).unwrap();
    w.until(60.0, "the user's reload", |w| w.uncovered_since(tab, from));
    report(
        "fix2_slow_loop",
        json!({"gap_seconds": gap, "agent_restarts_at_ms": starts, "loop_lasted_ms": now_ms() - t0, "then": refusal,
               "processes_left_after_each_death": left, "users_reload": "started the engine"}),
    );
}

/// A host the supervisor kills (SIGKILL from outside here; a stalled main thread) takes its
/// whole process tree with it before the slot may start again.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn fix2_a_killed_or_stalled_host_leaves_no_process() {
    let mut rows = BTreeMap::new();
    for how in ["sigkill", "stall"] {
        let mut w = Gk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let (other, _) = w.open_shown(&url("b", "/color?c=00ff00"));
        let processes = w.processes(tab);
        let pids: Vec<i32> = processes.iter().map(|p| p.0).collect();
        assert!(pids.len() >= 3, "{processes:?}");
        let from = w.events.len();
        let t0 = now_ms();
        if how == "sigkill" {
            // SAFETY: the test's own host.
            unsafe { libc::kill(w.host_pid(tab), libc::SIGKILL) };
        } else {
            w.send_op(tab, json!({"op": "stall", "ms": 60_000}));
        }
        let (t_failed, reason) = w.until(30.0, "host failure", |w| w.failed_since(from));
        let reaped = w.until(20.0, "reaped", |w| w.shell.supervisor().hosts().is_empty().then_some(now_ms()));
        let gone = w.try_until(10.0, |_| pids.iter().all(|p| !alive(*p)).then_some(now_ms()));
        let left: Vec<&(i32, String)> = processes.iter().filter(|p| alive(p.0)).collect();
        rows.insert(
            how,
            json!({"processes": processes.len(), "reason": reason, "failed_ms": t_failed - t0, "reaped_ms": reaped - t0,
                   "all_gone_ms": gone.map(|g| g - t0), "left": format!("{left:?}")}),
        );
        assert!(left.is_empty(), "{how}: {left:?}");
        // A crash names no tab: nothing reloads by itself; the user's reload does.
        w.run_for(500);
        assert!(w.shell.supervisor().hosts().is_empty());
        let from = w.events.len();
        w.c.select(&mut w.shell, other);
        let mut reload = w.shell.reload(other, NavCause::User);
        for _ in 0..50 {
            if reload.is_ok() {
                break;
            }
            w.run_for(100);
            reload = w.shell.reload(other, NavCause::User);
        }
        w.until(60.0, "the user's reload", |w| w.uncovered_since(other, from));
    }
    report("fix2_reap", json!(rows));
}

// ---- fix 3: where X3b's branch contradicted the contract as it is now ----

/// §15.5: an `agent` navigation loads like `user` (X3b loaded it as a cross-site link).
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn fix3_an_agent_navigation_loads_like_the_users() {
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/setcookies"));
    server_log(true);
    w.go(tab, &url("a", "/whoami?tag=user"), NavCause::User);
    w.go(tab, &url("a", "/whoami?tag=agent"), NavCause::Agent);
    w.run_for(500);
    let log = server_log(false);
    let mut rows = BTreeMap::new();
    for tag in ["user", "agent"] {
        let request = requests(&log, "/whoami", tag).pop().unwrap_or_else(|| panic!("no request for {tag}: {log}"));
        let beacon = requests(&log, "/beacon", tag).pop().unwrap_or_else(|| panic!("no beacon for {tag}: {log}"));
        rows.insert(tag, json!({"sec_fetch_site": request["sec_fetch_site"], "sec_fetch_user": request["sec_fetch_user"],
                                "cookie": request["cookie"], "cause": format!("{:?}", if tag == "user" { NavCause::User } else { NavCause::Agent })}));
        let _ = beacon;
    }
    report("fix3_agent_cause", json!(rows));
    assert_eq!(w.shell.tab(tab).unwrap().nav.cause(), Some(NavCause::Agent), "the shell keeps who loaded it");
    for tag in ["user", "agent"] {
        assert_eq!(rows[tag]["sec_fetch_site"], json!("none"), "{tag}: {}", rows[tag]);
        assert_eq!(rows[tag]["sec_fetch_user"], json!("?1"), "{tag}: {}", rows[tag]);
        let cookie = rows[tag]["cookie"].as_str().unwrap_or("");
        assert!(cookie.contains("strict=1") && cookie.contains("lax=1"), "{tag}: {cookie}");
    }
}

/// §7.4 rule 7 and the schema: an address over 8,192 units ends its tab (`url_too_long`),
/// never the host, and is never shown cut as if it were whole (X3b cut and marked it for
/// its own embedder; this schema has no mark).
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn fix3_an_address_over_the_bound_ends_only_its_tab() {
    let mut rows = BTreeMap::new();
    for (what, path) in [("same_document", "/long?len=9000"), ("cross_document", "/longdoc?len=9000")] {
        let mut w = Gk::new(Opts::test());
        let (other, _) = w.open_shown(&url("b", "/color?c=00ff00"));
        let from = w.events.len();
        let tab = w.open(&url("a", path));
        let fault = w.try_until(20.0, |w| w.fault_since(tab, from));
        let shown = w.shell.tab(tab).map(|t| t.nav.url().len());
        rows.insert(
            what,
            json!({"tab_fault": fault, "host_failed": w.failed_since(0).map(|f| f.1), "address_units_shown": shown}),
        );
        assert!(w.failed_since(0).is_none(), "{what}: the host failed");
        assert_eq!(fault.as_deref(), Some("url_too_long"), "{what}: {:?}", rows[what]);
        // The shell refuses to send one itself, and the host refuses one sent to it.
        w.c.select(&mut w.shell, other);
        w.go(other, &url("b", "/color?c=0000ff"), NavCause::User);
    }
    report("fix3_long_address", json!(rows));
}

/// §17a item 7: a host window opens only for a target that is shown, uncovered, not held
/// and placed, and closes when that ends. No input reaches a target under axio-control/1,
/// so nothing a page does opens one here; the test variant asks for one itself (`popup`: an
/// auto-hiding panel of the target's window, the kind Gecko uses for select lists, pickers
/// and validation bubbles). `place` stands in for the route this protocol lacks: without it
/// nothing is ever placed, so no host window opens at all.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn fix3_host_windows_open_only_for_a_shown_uncovered_placed_target() {
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ffff00"));
    let open = |w: &mut Gk| w.state(tab)["popups_open"].as_u64().unwrap_or(0);
    // Not placed (the product's state): refused.
    let unplaced = w.op(tab, json!({"op": "popup"}));
    let unplaced_open = open(&mut w);
    // Placed, shown, uncovered, not held: it opens (the control).
    w.op(tab, json!({"op": "place", "on": true}));
    let placed = w.op(tab, json!({"op": "popup"}));
    let placed_open = open(&mut w);
    // A new document commits under it: closed.
    w.go(tab, &url("a", "/color?c=00ffff"), NavCause::User);
    let after_commit = open(&mut w);
    // Open again, then the tab is hidden: closed, and none opens while hidden.
    let again = w.op(tab, json!({"op": "popup"}));
    let again_open = open(&mut w);
    let (other, _) = w.open_shown(&url("b", "/color?c=00ff00"));
    w.run_for(300);
    let hidden_open = open(&mut w);
    let hidden = w.op(tab, json!({"op": "popup"}));
    let hidden_after = open(&mut w);
    let _ = other;
    let counts = w.state(tab)["counts"].clone();
    report(
        "fix3_host_windows",
        json!({"unplaced": {"state": unplaced["state"], "open": unplaced_open},
               "placed_shown_uncovered": {"state": placed["state"], "open": placed_open},
               "after_a_commit": after_commit,
               "opened_again": {"state": again["state"], "open": again_open},
               "hidden": {"open_after_hiding": hidden_open, "asked_while_hidden": hidden["state"], "open": hidden_after},
               "refused": counts["popup_refused"]}),
    );
    assert_eq!(unplaced_open, 0, "a host window opened for a target that is nowhere on the screen: {unplaced}");
    assert_eq!(placed_open, 1, "the control: no host window for a placed, shown, uncovered target: {placed}");
    assert_eq!(after_commit, 0, "a host window stayed open over a new document");
    assert_eq!(again_open, 1, "{again}");
    assert_eq!(hidden_open, 0, "a host window stayed open over a hidden target");
    assert_eq!(hidden_after, 0, "a host window opened for a hidden target: {hidden}");
}

// ---- fix 4: restore of the visible tab only (§15.4, §15.5) ----

/// After a failure that names one tab, the visible other tab comes back by itself, as a
/// `restore`: no gesture, a cross-site initiator, not the destination's SameSite=Strict
/// cookies. The hidden tab waits; the named tab keeps its panel.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn fix4_only_the_visible_tab_is_restored_and_without_a_gesture() {
    let mut w = Gk::new(Opts::test());
    let (seed, _) = w.open_shown(&url("b", "/setcookies"));
    // First what a `restore` is on the wire, asked of a running host (its cookies are in
    // memory; after a killed host only those Gecko had written to disk are left).
    server_log(true);
    w.go(seed, &url("b", "/whoami?tag=live"), NavCause::Restore);
    w.run_for(500);
    let log = server_log(false);
    let live = requests(&log, "/whoami", "live").pop().expect("the live restore's request");
    let live_beacon = requests(&log, "/beacon", "live").pop().expect("the live restore's report");
    w.shell.close_tab(seed);
    let culprit = w.shell.open_tab(w.slot.clone(), &url("a", "/color?c=ff0000"), NavCause::User, false).unwrap();
    let hidden = w.shell.open_tab(w.slot.clone(), &url("c", "/color?c=0000ff"), NavCause::User, false).unwrap();
    let (visible, _) = w.open_shown(&url("b", "/whoami?tag=first"));
    w.until(30.0, "the hidden tabs commit", |w| {
        (w.shell.tab(culprit).unwrap().nav.host_generation() > 0
            && w.shell.tab(hidden).unwrap().nav.host_generation() > 0)
            .then_some(())
    });
    w.run_for(500);
    server_log(true);
    let from = w.events.len();
    let t0 = now_ms();
    // A fault the compositor would find in one tab's frames or layer: it names that tab.
    let target = w.target(culprit);
    w.shell.host_fault(target, "fence_timeout");
    let restored = w.try_until(30.0, |w| {
        w.events[from..].iter().find_map(|(_, e)| match e {
            ShellEvent::Restored { loading, .. } => Some(loading.clone()),
            _ => None,
        })
    });
    let back = restored.as_ref().and_then(|_| w.try_until(60.0, |w| w.uncovered_since(visible, from)));
    w.run_for(1000);
    let log = server_log(false);
    let request = requests(&log, "/whoami", "first").pop();
    let beacon = requests(&log, "/beacon", "first").pop();
    let others: Vec<String> = log["requests"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|r| r["path"] == json!("/color"))
        .map(|r| r["host"].as_str().unwrap_or("").to_owned())
        .collect();
    let panels = json!({"culprit": format!("{:?}", w.shell.tab(culprit).unwrap().panel), "hidden": format!("{:?}", w.shell.tab(hidden).unwrap().panel),
                        "visible": format!("{:?}", w.shell.tab(visible).unwrap().panel)});
    report(
        "fix4_restore",
        json!({"live_restore": {"request": live, "page": live_beacon["query"]},
               "restored": format!("{restored:?}"), "restore_to_uncover_ms": back.map(|b| b - t0), "request": request, "beacon_query": beacon.as_ref().map(|b| b["query"].clone()),
               "other_tabs_loaded": others, "panels": panels, "cause": format!("{:?}", w.shell.tab(visible).unwrap().nav.cause())}),
    );
    assert_eq!(restored, Some(vec![visible]), "only the visible tab that was not named reloads by itself");
    assert!(back.is_some(), "the restored tab did not come back");
    assert_eq!(w.shell.tab(visible).unwrap().nav.cause(), Some(NavCause::Restore));
    assert_eq!(w.shell.tab(hidden).unwrap().panel, Some(Panel::Unloaded));
    assert!(matches!(w.shell.tab(culprit).unwrap().panel, Some(Panel::HostFailed(_))));
    assert!(others.is_empty(), "a tab that was not visible loaded: {others:?}");
    let request = request.expect("the restore's request");
    let beacon = beacon.expect("the restored page's report");
    for (what, request, beacon) in [("live", &live, &live_beacon), ("after the failure", &request, &beacon)] {
        assert_eq!(request["sec_fetch_site"], json!("cross-site"), "{what}: {request}");
        assert_eq!(request["sec_fetch_user"], Value::Null, "{what}: {request}");
        let cookie = request["cookie"].as_str().unwrap_or("");
        assert!(!cookie.contains("strict=1"), "{what}: a restore carried the SameSite=Strict cookie: {cookie:?}");
        assert_eq!(
            (beacon["query"]["active"].clone(), beacon["query"]["been"].clone()),
            (json!("false"), json!("false")),
            "{what}: {beacon}"
        );
    }
    let cookie = live["cookie"].as_str().unwrap_or("");
    assert!(
        cookie.contains("lax=1"),
        "the control: a restore is a cross-site link, which carries the Lax cookie: {cookie:?}"
    );
    // The hidden tab loads when the user selects it, as the user's.
    let from = w.events.len();
    w.c.select(&mut w.shell, hidden);
    w.until(60.0, "the selected tab loads", |w| w.uncovered_since(hidden, from));
    assert_eq!(w.shell.tab(hidden).unwrap().nav.cause(), Some(NavCause::User));
}

// ---- fix 5: add-on scopes pinned shut (X3b review b3, finding 5) ----

/// An unpacked-and-zipped WebExtension, unsigned, that reports to the test server when it runs.
fn write_probe_addon(profile: &Path, directory: &str) {
    let dir = profile.join(directory);
    fs::create_dir_all(&dir).unwrap();
    let work = scratch("addon");
    fs::write(
        work.join("manifest.json"),
        json!({"manifest_version": 2, "name": "axio probe", "version": "1.0",
               "browser_specific_settings": {"gecko": {"id": "probe@axio.test"}},
               "permissions": ["http://*.localhost/*"], "background": {"scripts": ["background.js"]}})
        .to_string(),
    )
    .unwrap();
    fs::write(work.join("background.js"), format!("fetch('{}');\n", url("a", "/addon-ran?tag=addon"))).unwrap();
    let xpi = dir.join("probe@axio.test.xpi");
    let status = std::process::Command::new("/usr/bin/zip")
        .arg("-q")
        .arg("-0")
        .arg("-j")
        .arg(&xpi)
        .arg(work.join("manifest.json"))
        .arg(work.join("background.js"))
        .status()
        .unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&work);
}

/// What the engine made of the probe add-on: (known to the add-on manager, active, ran).
/// A start the host has to refuse because its profile is not locked: what the shell heard,
/// what the host logged, and whether the probe add-on ran in the meantime.
fn refused_start(opts: Opts) -> Value {
    let mut w = Gk::new(opts);
    let opened = w.shell.open_tab(w.slot.clone(), &url("a", "/color?c=ff0000"), NavCause::User, true);
    let reason = match opened {
        Err(refusal) => refusal.reason(),
        Ok(_) => match w.try_until(20.0, |w| w.failed_since(0)) {
            Some((_, reason)) => reason,
            None => "started".into(),
        },
    };
    w.run_for(2500);
    let log = w.host_log();
    let ran = !requests(&server_log(false), "/addon-ran", "addon").is_empty();
    json!({"reason": reason, "host_said": log.contains("fatal 70 profile_not_locked: "), "hello": w.ready_since(0).is_some(), "ran": ran})
}

const ADDON_PREFS: [&str; 4] =
    ["extensions.enabledScopes", "extensions.autoDisableScopes", "xpinstall.signatures.required", "xpinstall.enabled"];

#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn fix5_an_addon_dropped_into_the_profile_never_runs() {
    let mut rows = BTreeMap::new();
    // 1. The pin's file lock left out, an add-on in the profile, and a profile that says
    //    every scope is on: the host refuses to start (review of the harvest, finding 4:
    //    the lock is the host's own condition, not the test's). The probe is unsigned, so
    //    this run also switches signature checks off in the pin's user.js.
    let profile = scratch("profile");
    write_probe_addon(&profile, "extensions");
    fs::write(
        profile.join("prefs.js"),
        "user_pref(\"extensions.autoDisableScopes\", 0);\nuser_pref(\"extensions.enabledScopes\", 15);\n",
    )
    .unwrap();
    server_log(true);
    let mut opts = Opts::test();
    opts.profile = Some(profile.clone());
    opts.locks = vec![];
    opts.user_js = "user_pref(\"xpinstall.signatures.required\", false);\n".into();
    let first = refused_start(opts.clone());
    // 2. The same profile again, with whatever the first run wrote into it.
    let second = refused_start(opts);
    rows.insert("no_lock_first_start", first.clone());
    rows.insert("no_lock_second_start", second.clone());
    // 3. The pin as it ships: a directory named `extensions` in the profile stops the start.
    let mut opts = Opts::test();
    opts.profile = Some(profile.clone());
    let mut w = Gk::new(opts);
    let refused = w.shell.open_tab(w.slot.clone(), &url("a", "/color?c=ff0000"), NavCause::User, true);
    let refusal = refused.err().map(|r| r.reason()).unwrap_or_default();
    drop(w);
    // 4. And a profile the shell made: `extensions` is a file, the engine runs, nothing is there.
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let prefs = w.op(tab, json!({"op": "prefs", "names": ADDON_PREFS}))["prefs"].clone();
    let is_file =
        PROFILE_LOCKS.iter().all(|n| fs::symlink_metadata(w.profile.join(n)).map(|m| m.is_file()).unwrap_or(false));
    let clean = w.op(tab, json!({"op": "addons"}));
    let foreign: Vec<Value> = clean["addons"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|a| a["builtin"] != json!(true))
        .collect();
    drop(w);
    let _ = fs::remove_dir_all(&profile);
    report(
        "fix5_addons",
        json!({"prefs": prefs, "rows": rows, "extensions_directory_in_profile": refusal, "extensions_is_a_file": is_file, "addons_not_built_in": foreign}),
    );
    assert_eq!(prefs["extensions.enabledScopes"], json!(4), "{prefs}");
    assert_eq!(prefs["extensions.autoDisableScopes"], json!(15), "{prefs}");
    for row in [&first, &second] {
        assert_eq!(row["ran"], json!(false), "the profile add-on ran: {row}");
        assert_eq!(row["reason"], json!("host_refused_to_start"), "{row}");
        assert_eq!(row["host_said"], json!(true), "{row}");
    }
    assert!(refusal.starts_with("profile_prefs"), "an extensions directory did not stop the start: {refusal:?}");
    assert!(is_file && foreign.is_empty(), "{foreign:?}");
}

// ---- fix round 1: the review of the harvest (docs/native/reviews/m1-x3b-harvest-security.md) ----

/// The review's `winlist.m`, compiled once: the window server's list for some pids.
fn winlist() -> &'static PathBuf {
    static TOOL: OnceLock<PathBuf> = OnceLock::new();
    TOOL.get_or_init(|| {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/gecko-host-remote/tests/winlist.m");
        let out = scratch("winlist").join("winlist");
        let made = std::process::Command::new("/usr/bin/cc")
            .args(["-fobjc-arc", "-framework", "Cocoa", "-o"])
            .arg(&out)
            .arg(&source)
            .status()
            .expect("cc");
        assert!(made.success(), "cc could not build {}", source.display());
        out
    })
}

/// Every process in the process group of `pid` (a host and its children).
fn group_of(pid: i32) -> Vec<i32> {
    let out = std::process::Command::new("/bin/ps").args(["-axo", "pid=,pgid="]).output().expect("ps");
    let rows: Vec<(i32, i32)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace().map(|v| v.parse::<i32>());
            Some((it.next()?.ok()?, it.next()?.ok()?))
        })
        .collect();
    let group = rows.iter().find(|r| r.0 == pid).map(|r| r.1).unwrap_or(pid);
    rows.into_iter().filter(|r| r.1 == group).map(|r| r.0).collect()
}

/// Windows of the host's processes that the window server has on screen and not fully
/// transparent. A target's own window is concealed and is not among them.
fn host_windows(pid: i32) -> Vec<Value> {
    let pids: Vec<String> = group_of(pid).iter().map(i32::to_string).collect();
    let out = std::process::Command::new(winlist()).args(&pids).output().expect("winlist");
    let all: Value = serde_json::from_slice(&out.stdout).unwrap_or(json!([]));
    all.as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|w| {
            let on = w["onscreen"].as_bool().unwrap_or_else(|| w["onscreen"].as_i64().unwrap_or(0) != 0);
            on && w["alpha"].as_f64().unwrap_or(0.0) > 0.0
        })
        .collect()
}

impl Gk {
    /// Runs for `ms` and returns every host window that was on screen at some sample.
    fn watch_windows(&mut self, pid: i32, ms: u64) -> Vec<Value> {
        let end = Instant::now() + Duration::from_millis(ms);
        let mut seen: Vec<Value> = vec![];
        while Instant::now() < end {
            self.run_for(80);
            for w in host_windows(pid) {
                if !seen.iter().any(|s| s["id"] == w["id"]) {
                    seen.push(w);
                }
            }
        }
        seen
    }

    fn prompt_since(&self, tab: TabId, from: usize) -> Option<(u64, RequestDetail)> {
        self.events[from..].iter().find_map(|(_, e)| match e {
            ShellEvent::Prompt { tab: x, kind: RequestKind::Download, req, detail, .. } if *x == tab => {
                Some((*req, detail.clone()))
            }
            _ => None,
        })
    }
}

/// Review finding 1 (`probe_product_savepanel.py`, `probe_windows.py`): what a page does
/// without any input opens no window of the host. A download and an unknown content type
/// opened AppKit's Save panel, and leaving for another application's scheme opened Gecko's
/// "open this link?" dialog, for a target that was hidden, covered and never placed. Now a
/// download asks the shell (`download_request`) and is written only on its `answer`, into
/// the directory the pin names; another application's scheme is refused with a `notice`.
/// The windows are the window server's own list for the host's process group.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r1_a_page_opens_no_window_of_the_host() {
    let mut rows = BTreeMap::new();
    // The product application, as the review ran it: the tab is hidden behind another one.
    for build in ["product", "test"] {
        let saved = scratch("downloads");
        let mut opts = Opts::test();
        opts.build = build;
        opts.allow_test = build == "test";
        opts.env.push(("AXIO_GECKO_DOWNLOAD_DIR".into(), saved.display().to_string()));
        let mut w = Gk::new(opts);
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let pid = w.host_pid(tab);
        assert!(pid > 0);
        let (front, _) = w.open_shown(&url("b", "/color?c=00ff00"));
        let base: Vec<Value> = host_windows(pid);
        assert!(base.is_empty(), "{build}: a window of the host is on screen before any page asked: {base:?}");
        let mut pages = vec![];
        for path in ["/download", "/unknown", "/go?to=dict%3A%2F%2Faxio", "/go?to=mailto%3Aaxio%40example.invalid"] {
            let from = w.events.len();
            w.shell.navigate(tab, &url("a", path), NavCause::User).unwrap();
            let seen = w.watch_windows(pid, 3000);
            let asked = w.events[from..].iter().any(|(_, e)| {
                matches!(e, ShellEvent::Prompt { tab: x, kind: RequestKind::Download, .. }
                          | ShellEvent::Refused { tab: x, kind: RequestKind::Download, .. } if *x == tab)
            });
            // An unanswered request would refuse the next one of its kind.
            w.shell.answer(tab, RequestKind::Download, false);
            let notices = w.shell.tab(tab).unwrap().notices.get(&NoticeKind::ExternalProtocol).copied().unwrap_or(0);
            pages.push(json!({"page": path, "hidden": true, "host_windows_on_screen": seen, "download_reached_the_shell": asked, "external_protocol_notices": notices}));
            assert!(seen.is_empty(), "{build} {path}: a window of the host on screen for a hidden tab: {seen:?}");
            if path.starts_with("/go") {
                assert!(notices >= 1, "{build} {path}: the refusal was not reported");
            } else {
                assert!(asked, "{build} {path}: the download did not reach the shell");
            }
        }
        // The same for the tab in front, and the shell's answers.
        let from = w.events.len();
        w.shell.navigate(front, &url("b", "/download?name=..%2F..%2Fescape.bin"), NavCause::User).unwrap();
        let (_, detail) = w.until(20.0, "the download's prompt", |w| w.prompt_since(front, from));
        let seen_refused = w.watch_windows(pid, 1500);
        w.shell.answer(front, RequestKind::Download, false);
        w.run_for(1500);
        let after_no: Vec<String> =
            fs::read_dir(&saved).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        let from = w.events.len();
        w.shell.navigate(front, &url("b", "/unknown"), NavCause::User).unwrap();
        w.until(20.0, "the second download's prompt", |w| w.prompt_since(front, from));
        w.shell.answer(front, RequestKind::Download, true);
        let seen_allowed = w.watch_windows(pid, 2500);
        let after_yes: Vec<(String, u64)> = fs::read_dir(&saved)
            .unwrap()
            .flatten()
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.metadata().map(|m| m.len()).unwrap_or(0)))
            .filter(|f| !f.0.ends_with(".part"))
            .collect();
        let mut row = json!({"pages": pages, "prompt": format!("{detail:?}"), "saved_after_no": after_no, "saved_after_yes": after_yes,
                             "host_windows_while_asking": seen_refused, "host_windows_while_saving": seen_allowed});
        assert!(seen_refused.is_empty() && seen_allowed.is_empty(), "{build}: {seen_refused:?} {seen_allowed:?}");
        match &detail {
            RequestDetail::Download { filename, url: from_url } => {
                assert!(!filename.contains('/') && !filename.starts_with('.'), "{filename}");
                assert!(from_url.contains("/download"), "{from_url}");
            }
            other => panic!("{build}: not a download prompt: {other:?}"),
        }
        assert!(after_no.is_empty(), "{build}: a refused download was written: {after_no:?}");
        assert_eq!(after_yes.len(), 1, "{build}: the allowed download is not in the pinned directory: {after_yes:?}");
        assert_eq!(after_yes[0].1, 64 * 18, "{build}: {after_yes:?}");
        if build == "test" {
            // The net behind the routes: a native panel by a road the host does not answer
            // is taken off the screen by the sweep, and Gecko knows only target windows.
            let opened = w.op(front, json!({"op": "native_panel"}));
            let dialog = w.op(front, json!({"op": "gecko_window"}));
            let during = w.watch_windows(pid, 1000);
            row["gecko_window"] =
                json!({"asked": dialog, "on_screen": during.iter().filter(|x| x["name"] != json!("Open")).count()});
            let left = host_windows(pid);
            let known = w.op(front, json!({"op": "windows"}));
            row["sweep"] = json!({"asked": opened, "left_on_screen": left, "gate": known["gate"], "gecko_windows": known["windows"]});
            assert!(left.is_empty(), "the sweep left a native window: {left:?}");
            assert!(known["gate"]["native_window_closed"].as_u64().unwrap_or(0) >= 1, "{known}");
            assert!(known["gate"]["gecko_window_closed"].as_u64().unwrap_or(0) >= 1, "{known}");
            let strangers: Vec<&Value> = known["windows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|x| x["url"] != json!("chrome://geckohost/content/target.xhtml"))
                .collect();
            assert!(strangers.is_empty(), "{strangers:?}");
        }
        rows.insert(build, row);
    }
    report("r1_host_windows", json!(rows));
}

/// The identity of what a tab holds, from the host's `state`: the browsing context, the
/// document in it, and its address. A page that was left alone has all three unchanged.
fn same_document(state: &Value) -> (Value, Value, Value) {
    (state["browsing_context"].clone(), state["document"].clone(), state["url"].clone())
}

/// What the sampler read at the centre of the published tree.
fn colour_of(sample: &Value) -> &'static str {
    let v = |i: usize| sample[i].as_f64().unwrap_or(0.0);
    let (r, g, b, a) = (v(1), v(2), v(3), v(4));
    if a < 128.0 {
        "none"
    } else if r > 200.0 && g < 60.0 && b < 60.0 {
        "red"
    } else if g > 200.0 && r < 60.0 && b < 60.0 {
        "green"
    } else {
        "other"
    }
}

/// Review finding 2 (`probe_hold.py stall:150`; I3, §17a item 2). One visible, uncovered
/// tab alternates between a red page of one site and a green page of another. A thread
/// inside the Gecko parent samples what the tab's context publishes about every
/// millisecond (the review's sampler). The parent's main thread is made busy for 150 ms
/// from the moment the document's response has been handed on, which is when Gecko's GPU
/// process can present the new document without it. Exposed, as the review counts it: the
/// new page's colour is in the published tree before the host's `commit` line. Stricter,
/// also counted: before the shell's `commit_ack` lifted the hold.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r1_the_hold_leads_geckos_compositor_under_a_busy_parent() {
    let n: usize = std::env::var("AXIO_GK_HOLD_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(12);
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let target = w.target(tab);
    let mut modes = BTreeMap::new();
    for stall in [0u64, 150] {
        let mut rows = vec![];
        for i in 0..n {
            let (colour, site, want) = if i % 2 == 0 { ("00ff00", "b", "green") } else { ("ff0000", "a", "red") };
            w.op(tab, json!({"op": "watch", "ms": 2500}));
            if stall > 0 {
                w.op(tab, json!({"op": "stall_on", "ms": stall}));
            }
            w.run_for(150);
            w.go(tab, &url(site, &format!("/color?c={colour}&i={i}&stall={stall}")), NavCause::User);
            let gen = w.shell.tab(tab).unwrap().nav.host_generation();
            let mut watched = Value::Null;
            for _ in 0..60 {
                w.run_for(100);
                watched = w.op(tab, json!({"op": "watch_result"}))["result"].clone();
                if !watched.is_null() {
                    break;
                }
            }
            assert!(watched["error"].is_null() && watched["samples"].is_array(), "the sampler: {watched}");
            let at = |kind: &str| w.host_times(kind).get(&(target, gen)).copied();
            let (t_commit, t_shown, t_paint) = (
                at("commit").expect("commit line"),
                at("shown").expect("shown line"),
                at("first_paint").expect("first_paint line"),
            );
            // The stall this navigation ran under: the last one logged before its commit line.
            let stalled_at = w
                .host_log()
                .lines()
                .filter(|l| l.starts_with("axio-gecko stall "))
                .filter_map(|l| l.split(' ').find_map(|kv| kv.strip_prefix("at=")).and_then(|v| v.parse::<f64>().ok()))
                .filter(|t| *t < t_commit)
                .fold(None, |_, t| Some(t));
            let samples = watched["samples"].as_array().unwrap();
            let t_new = samples.iter().find(|s| colour_of(s) == want).and_then(|s| s[0].as_f64());
            let t_new = t_new.unwrap_or_else(|| panic!("the new page never showed in the published tree: {watched}"));
            rows.push(json!({
                "i": i, "gen": gen,
                "new_colour_rel_commit_ms": t_new - t_commit,
                "new_colour_rel_ack_ms": t_new - t_shown,
                "first_paint_before_new_colour_ms": t_new - t_paint,
                "stall_before_commit_ms": stalled_at.map(|t| t_commit - t),
                "samples": watched["count"], "max_gap_ms": watched["max_gap_ms"],
            }));
        }
        let col = |name: &str| -> Vec<f64> { rows.iter().filter_map(|r| r[name].as_f64()).collect() };
        let range = |v: &[f64]| {
            json!([
                v.iter().copied().fold(f64::INFINITY, f64::min),
                v.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            ])
        };
        let before_commit = col("new_colour_rel_commit_ms").iter().filter(|v| **v < 0.0).count();
        let before_ack = col("new_colour_rel_ack_ms").iter().filter(|v| **v < 0.0).count();
        modes.insert(
            if stall > 0 { "parent_busy_150ms" } else { "idle" },
            json!({"navigations": rows.len(), "new_page_before_the_commit_line": before_commit, "new_page_before_the_ack": before_ack,
                   "new_colour_rel_commit_ms": range(&col("new_colour_rel_commit_ms")),
                   "new_colour_rel_ack_ms": range(&col("new_colour_rel_ack_ms")),
                   "first_paint_before_new_colour_ms": range(&col("first_paint_before_new_colour_ms")),
                   "stalls_before_commit": col("stall_before_commit_ms").len(), "rows": rows}),
        );
    }
    // The price of holding at the response: one that becomes no document must give the
    // page back. A 204 and a download the shell refuses: shown again, same generation.
    let mut released = BTreeMap::new();
    for path in ["/nocontent", "/download"] {
        let gen = w.shell.tab(tab).unwrap().nav.host_generation();
        let before = w.state(tab);
        w.shell.navigate(tab, &url("a", path), NavCause::User).unwrap();
        w.run_for(700);
        w.shell.answer(tab, RequestKind::Download, false);
        let mut state = Value::Null;
        let shown_again = (0..30).any(|_| {
            w.run_for(100);
            state = w.state(tab);
            state["held"] == json!(false)
        });
        released.insert(
            path,
            json!({"shown_again": shown_again, "gen_before": gen, "gen": state["gen"],
                                     "same_document": same_document(&before) == same_document(&state)}),
        );
        assert!(shown_again && state["gen"] == json!(gen), "{path}: the page stayed held: {state}");
        assert_eq!(same_document(&before), same_document(&state), "{path}: the page was replaced: {state}");
    }
    report("r1_hold", json!({"conditions": conditions(), "modes": modes, "no_document": released}));
    let busy = &modes["parent_busy_150ms"];
    // The condition has to have been there: every navigation ran under a stall that began
    // before the parent reported the commit.
    assert_eq!(busy["stalls_before_commit"], json!(n), "the stall did not come before the commit: {busy}");
    for (mode, m) in &modes {
        assert_eq!(
            m["new_page_before_the_commit_line"],
            json!(0),
            "{mode}: the new document was published before the hold"
        );
        assert_eq!(
            m["new_page_before_the_ack"],
            json!(0),
            "{mode}: the new document was published before the shell's ack"
        );
        // `first_paint` stays sound: never more than a refresh ahead of the published tree.
        assert!(m["first_paint_before_new_colour_ms"][1].as_f64().unwrap() < 17.0, "{mode}: {m}");
    }
}

/// Review finding 3 (`probe_renav.py`): a page that starts a navigation of its own tab every
/// 60 ms, each to an address that answers late, stays under Gecko's rate limit, so fix 1's
/// retry never applied: each of the page's loads replaced the shell's and restarted the
/// time the host gave it. The shell's navigation to a site that answers after 300 ms did
/// nothing, 3 of 3, with no `nav_fail`. Now it wins (or ends) within a bounded time.
/// Re-check (`probe_retry_events.py`, problem 2): with a target that answers after 100 ms or
/// more the host said `nav_fail` at about 320 ms and the load then committed with no
/// navigation id, 9 of 9; a commit of the address was not enough to ask for.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r1_a_page_that_keeps_navigating_cannot_hold_the_shells_navigation() {
    let mut w = Gk::new(Opts::test());
    let mut rows = vec![];
    for answer_ms in [0u64, 100, 300, 300, 300] {
        let (tab, _) = w.open_shown(&url("a", "/renav?every=60"));
        w.run_for(1500);
        let to = url("b", &format!("/slow?ms={answer_ms}&c=00ff00&n={}", rows.len()));
        let from = w.events.len();
        let t0 = now_ms();
        w.shell.navigate(tab, &to, NavCause::User).unwrap();
        // 8 s, as the review waited. A navigation ends exactly once (re-check, problem 2):
        // by its own commit, which carries its id (the shell then knows the document as
        // the user's), or by one `nav_fail`. So until the address is committed the
        // navigation stays pending and nothing is reported as failed, and the commit is
        // the navigation's, not a page's.
        let mut ended_before_commit: Option<f64> = None;
        let mut failed_before_commit = false;
        let committed = w.try_until(8.0, |w| {
            let t = w.shell.tab(tab).unwrap();
            if w.committed_since(tab, from).is_some() && t.nav.url() == to {
                return Some(now_ms());
            }
            failed_before_commit |= t.nav.failure().is_some();
            if t.nav.pending().is_none() && ended_before_commit.is_none() {
                ended_before_commit = Some(now_ms() - t0);
            }
            None
        });
        let state = w.state(tab);
        let t = w.shell.tab(tab).unwrap();
        let pending = t.nav.pending().is_some();
        rows.push(json!({
            "shell_target_answers_after_ms": answer_ms,
            "result": match committed { Some(_) => "commit", None if pending => "nothing in 8 s, still pending", None => "ended without a commit" },
            "ms": committed.map(|t| t - t0),
            "address": t.nav.url(),
            "commit_is_the_navigations": committed.is_some() && t.nav.cause() == Some(NavCause::User),
            "ended_before_its_commit_ms": ended_before_commit,
            "reported_failed_before_its_commit": failed_before_commit,
            "failure_after": t.nav.failure().is_some(),
            "replaced_and_retried": state["counts"]["navigation_replaced"],
        }));
        w.shell.close_tab(tab);
    }
    report("r1_renav", json!({"rows": rows}));
    for row in &rows {
        assert_eq!(row["result"], json!("commit"), "the shell's navigation did not win: {row}");
        assert!(row["ms"].as_f64().unwrap() < 2000.0, "{row}");
        assert!(
            row["commit_is_the_navigations"] == json!(true)
                && row["ended_before_its_commit_ms"].is_null()
                && row["reported_failed_before_its_commit"] == json!(false)
                && row["failure_after"] == json!(false),
            "the navigation was ended before its commit, or the commit is not its own: {row}"
        );
    }
    // The host's own stop still ends a navigation as cancelled, without a second try.
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    w.shell.navigate(tab, &url("b", "/slow?ms=5000&c=00ff00"), NavCause::User).unwrap();
    w.run_for(600);
    w.op(tab, json!({"op": "stop"}));
    let stopped = w.try_until(5.0, |w| w.shell.tab(tab).unwrap().nav.pending().is_none().then_some(()));
    let state = w.state(tab);
    let stop = json!({"ended": stopped.is_some(), "address": w.shell.tab(tab).unwrap().nav.url(), "retried": state["counts"]["navigation_replaced"]});
    report("r1_renav_stop", stop.clone());
    assert!(stopped.is_some() && state["counts"]["navigation_replaced"].is_null(), "{stop}");
    assert_eq!(w.shell.tab(tab).unwrap().nav.url(), url("a", "/color?c=ff0000"));
}

/// Review finding 4 (`probe_addons.py`, and by reading). The lock on the profile was only
/// in this suite's own pin, and the profile has a second add-on directory,
/// `system-extensions`, in the one scope the preferences leave on. Now the host checks at
/// `init` that both are plain files and refuses to start otherwise, so a pin that leaves
/// the lock out, wholly or for the second directory, gets no engine; and a pin with the
/// lock refuses a profile that has either directory before anything starts.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r1_the_profile_lock_is_the_hosts_condition_and_covers_system_extensions() {
    let mut rows = BTreeMap::new();
    server_log(true);
    // 1. A new profile and a pin without any lock.
    let mut opts = Opts::test();
    opts.locks = vec![];
    rows.insert("pin_without_locks", refused_start(opts));
    // 2. The review's case: the first directory locked, the probe add-on in the second.
    let profile = scratch("profile");
    write_probe_addon(&profile, "system-extensions");
    let mut opts = Opts::test();
    opts.profile = Some(profile.clone());
    opts.locks = vec!["extensions"];
    opts.user_js = "user_pref(\"xpinstall.signatures.required\", false);\n".into();
    rows.insert("only_extensions_locked_addon_in_system_extensions", refused_start(opts));
    // 3. The pin with both locks on that profile: the shell refuses before any start.
    let mut opts = Opts::test();
    opts.profile = Some(profile.clone());
    let mut w = Gk::new(opts);
    let refused = w.shell.open_tab(w.slot.clone(), &url("a", "/color?c=ff0000"), NavCause::User, true);
    let refusal = refused.err().map(|r| r.reason()).unwrap_or_default();
    drop(w);
    // 4. The product application with both locks: it starts, and stays.
    let mut opts = Opts::test();
    opts.build = "product";
    opts.allow_test = false;
    let mut w = Gk::new(opts);
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    w.run_for(3000);
    let alive = alive(w.host_pid(tab)) && w.failed_since(0).is_none();
    let files: Vec<bool> = PROFILE_LOCKS
        .iter()
        .map(|n| fs::symlink_metadata(w.profile.join(n)).map(|m| m.is_file()).unwrap_or(false))
        .collect();
    drop(w);
    let _ = fs::remove_dir_all(&profile);
    report(
        "r1_profile_lock",
        json!({"rows": rows, "system_extensions_directory_in_profile": refusal, "product_with_locks": {"alive_after_3s": alive, "locks_are_files": files}}),
    );
    for (name, row) in &rows {
        assert_eq!(
            row["reason"],
            json!("host_refused_to_start"),
            "{name}: the host started without its profile lock: {row}"
        );
        assert!(
            row["host_said"] == json!(true) && row["hello"] == json!(false) && row["ran"] == json!(false),
            "{name}: {row}"
        );
    }
    assert_eq!(refusal, "profile_prefs: system-extensions is not a file");
    assert!(alive && files == [true, true], "{files:?}");
}

// ---- re-check of fix round 1 (native/review/m1-x3b-recheck) ----

/// Re-check, small item (`probe_fatal_exit.py`): after `fatal profile_not_locked` the host
/// stayed alive (15 s, 3 of 3), so only the supervisor's kill bounded it. Here nobody kills
/// it: the product application is started the way the supervisor starts it (the channel on
/// descriptor 3, its own process group), with a profile that has one of the two locks, and
/// is left alone after its `fatal`. It has to end by itself and leave no process.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r2_the_host_ends_itself_after_fatal() {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    let mut rows = vec![];
    for round in 0..3 {
        let dir = scratch("fatal");
        let profile = dir.join("profile");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("user.js"), "// written by the test\n").unwrap();
        fs::write(profile.join("extensions"), "").unwrap();
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let fd = theirs.as_raw_fd();
        let log = fs::File::create(dir.join("host.log")).unwrap();
        let mut command = std::process::Command::new(engine_dir().join("Contents/MacOS/firefox"));
        command
            .arg("-app")
            .arg(apps_dir().join("product").join("application.ini"))
            .arg("-profile")
            .arg(&profile)
            .arg("-no-remote")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", std::env::var("HOME").unwrap_or_default())
            .env("TMPDIR", std::env::temp_dir())
            .env("AXIO_GECKO_HOST_CHANNEL_FD", "3")
            .env("AXIO_GECKO_VIEW", "480x320")
            .env("MOZ_APP_NO_DOCK", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0);
        // SAFETY: dup2 is async-signal-safe; the copy on 3 is not close-on-exec.
        unsafe {
            command
                .pre_exec(move || if libc::dup2(fd, 3) == 3 { Ok(()) } else { Err(std::io::Error::last_os_error()) });
        }
        let t0 = now_ms();
        let mut child: Child = command.spawn().unwrap();
        drop(theirs);
        let pid = child.id() as i32;
        writeln!(
            ours,
            "{}",
            json!({"cmd": "init", "protocol": 1, "token": format!("{:032x}", 0x5eed_u128 + round), "identity": 1})
        )
        .unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let mut first = String::new();
        let _ = BufReader::new(ours.try_clone().unwrap()).read_line(&mut first);
        let t_fatal = now_ms();
        let event: Value = serde_json::from_str(&first).unwrap_or(Value::Null);
        // Nobody kills it for 15 s, as in the review.
        let mut status = None;
        while status.is_none() && now_ms() - t_fatal < 15_000.0 {
            status = child.try_wait().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        let exited_ms = status.map(|_| now_ms() - t_fatal);
        std::thread::sleep(Duration::from_millis(1500));
        let left: Vec<i32> = group_of(pid).into_iter().filter(|p| alive(*p)).collect();
        rows.push(json!({
            "spawn_to_fatal_ms": t_fatal - t0, "event": event["event"], "reason": event["reason"],
            "exited_by_itself_after_ms": exited_ms, "exit_code": status.and_then(|s| s.code()),
            "processes_left_1500ms_later": left,
        }));
        if status.is_none() {
            // SAFETY: the group is this test's own child and what it started.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        let _ = child.wait();
        let _ = fs::remove_dir_all(&dir);
    }
    report("r2_fatal_exit", json!({"rows": rows}));
    for row in &rows {
        assert_eq!(row["event"], json!("fatal"), "{row}");
        assert!(row["reason"].as_str().unwrap_or("").starts_with("profile_not_locked: "), "{row}");
        let exited = row["exited_by_itself_after_ms"].as_f64();
        assert!(exited.is_some_and(|ms| ms < 2000.0), "the host did not end itself after `fatal`: {row}");
        assert_eq!(row["processes_left_1500ms_later"], json!([]), "{row}");
    }
}

/// Re-check, problem 1 (`probe_hold2.py sw`; I3). Fix round 1 put the hold on when a
/// document's response arrives in the parent, and heard of responses only through the
/// network's own notifications. A service worker's answer is none of those: site b's
/// document was in the un-held tree 60 to 77 ms before the commit, under site a's address,
/// in 10 of 12 rounds. This is the reviewer's probe, for every road a top-level response
/// takes that was named: a document the worker makes, the network's answer handed on by
/// the worker, a response from Gecko's cache, `multipart/x-mixed-replace`, and a response
/// without a content type. A stage page of site a sends its own tab to site b, without
/// input, while the parent's main thread is busy 120 ms in every 121 (the review's
/// `train`). Exposed: the new colour in the published tree before the host's `commit` line.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r2_the_hold_leads_for_a_service_workers_answer_and_every_response_road() {
    let n: usize = std::env::var("AXIO_GK_HOLD_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(12);
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let target = w.target(tab);
    // Site b's worker, registered and in control of /sw/.
    server_log(true);
    w.go(tab, &url("b", "/sw/register"), NavCause::User);
    let mut ready = false;
    for _ in 0..100 {
        w.run_for(100);
        let log = server_log(false);
        assert!(requests(&log, "/beacon", "sw-failed").is_empty(), "the service worker did not register");
        if !requests(&log, "/beacon", "sw-ready").is_empty() {
            ready = true;
            break;
        }
    }
    assert!(ready, "the service worker did not become ready");
    w.run_for(500);
    // Gecko's cache holds both pages of the cached road before its rounds.
    for colour in ["00ff00", "ff0000"] {
        w.go(tab, &url("b", &format!("/cached?c={colour}")), NavCause::User);
    }
    let mut kinds = BTreeMap::new();
    for (kind, rounds) in [("sw", n), ("sw_pass", n / 2), ("cached", n / 2), ("multipart", n / 2), ("notype", n / 2)] {
        let mut rows = vec![];
        for i in 0..rounds {
            let (new, old, want) = if i % 2 == 0 { ("00ff00", "ff0000", "green") } else { ("ff0000", "00ff00", "red") };
            let to = match kind {
                "sw" => url("b", &format!("/sw/doc?c={new}&i={i}")),
                "sw_pass" => url("b", &format!("/sw/pass?c={new}&i={i}")),
                "cached" => url("b", &format!("/cached?c={new}")),
                "multipart" => url("b", &format!("/multipart?c={new}&i={i}")),
                _ => url("b", &format!("/notype?c={new}&i={i}")),
            };
            let stage = format!(
                "/to?c={old}&after=900&k={kind}{i}&to={}",
                to.replace('%', "%25").replace('&', "%26").replace('?', "%3F")
            );
            w.go(tab, &url("a", &stage), NavCause::User);
            let stage_gen = w.shell.tab(tab).unwrap().nav.host_generation();
            let from = w.events.len();
            w.op(tab, json!({"op": "watch", "ms": 2800}));
            w.op(tab, json!({"op": "train", "busy_ms": 120, "idle_ms": 1, "ms": 2200}));
            let committed = w.try_until(8.0, |w| {
                (w.committed_since(tab, from).is_some() && w.shell.tab(tab).unwrap().nav.url() == to).then_some(())
            });
            assert!(committed.is_some(), "{kind} {i}: the page's navigation did not commit\n{}", w.diagnostics());
            let gen = w.shell.tab(tab).unwrap().nav.host_generation();
            let mut watched = Value::Null;
            for _ in 0..80 {
                w.run_for(100);
                watched = w.op(tab, json!({"op": "watch_result"}))["result"].clone();
                if !watched.is_null() {
                    break;
                }
            }
            assert!(watched["error"].is_null() && watched["samples"].is_array(), "the sampler: {watched}");
            let at = |kind: &str, gen: u64| w.host_times(kind).get(&(target, gen)).copied();
            let t_commit = at("commit", gen).expect("commit line");
            // The early hold: the stage document, shown after its ack, held again before
            // the new document's commit.
            let held_early = match (at("held", stage_gen), at("shown", stage_gen)) {
                (Some(held), Some(shown)) if held > shown && held < t_commit => Some(t_commit - held),
                _ => None,
            };
            let samples = watched["samples"].as_array().unwrap();
            let t_new = samples.iter().find(|s| colour_of(s) == want).and_then(|s| s[0].as_f64());
            rows.push(json!({
                "i": i, "gen": gen, "generations": gen - stage_gen,
                "new_colour_seen": t_new.is_some(),
                "new_colour_rel_commit_ms": t_new.map(|t| t - t_commit),
                "held_before_commit_ms": held_early,
                "samples": watched["count"], "max_gap_ms": watched["max_gap_ms"],
            }));
            w.run_for(200);
        }
        let exposed: Vec<f64> = rows
            .iter()
            .filter_map(|r| r["new_colour_rel_commit_ms"].as_f64())
            .filter(|v| *v < 0.0)
            .map(|v| -v)
            .collect();
        let held: Vec<f64> = rows.iter().filter_map(|r| r["held_before_commit_ms"].as_f64()).collect();
        let seen = rows.iter().filter(|r| r["new_colour_seen"] == json!(true)).count();
        kinds.insert(
            kind,
            json!({"rounds": rows.len(), "new_colour_seen": seen, "exposed": exposed.len(), "exposed_ms": exposed,
                   "held_before_the_commit": held.len(), "held_before_commit_ms": spread(&mut held.clone()), "rows": rows}),
        );
    }
    // The cached road was the cache's: the server answered each page once, when it was primed.
    let cached_requests = requests(&server_log(false), "/cached", "").len();
    report(
        "r2_hold_roads",
        json!({"conditions": conditions(), "kinds": kinds, "cached_requests_at_the_server": cached_requests}),
    );
    assert_eq!(cached_requests, 2, "the cached road went to the network");
    for (kind, k) in &kinds {
        assert_eq!(k["new_colour_seen"], k["rounds"], "{kind}: the new document never showed: {k}");
        assert_eq!(k["exposed"], json!(0), "{kind}: the new document was published before its commit: {k}");
        assert_eq!(k["held_before_the_commit"], k["rounds"], "{kind}: no hold before the commit: {k}");
    }
}

// ---- re-check of fix round 2 (native/review/m1-x3b-recheck2) ----

/// Re-check 2, problem 1 (`probe_roads.py quiet204`). A page that does nothing; the shell
/// navigates its tab to an address that answers 204 or 205. The host took the answer's
/// aborted channel for a navigation the page had replaced, gave the tab a new browsing
/// context and asked again: the page was gone and the tab blank under the old address, 10
/// of 10. The navigation has to end once, cancelled, and the page has to be the same page:
/// same browsing context, same document, still painting its colour, not held.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r3_a_navigation_answered_with_no_content_leaves_the_page() {
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000&t=stays"));
    let mut rows = vec![];
    for (site, path) in [
        ("b", "/nocontent"),
        ("b", "/nocontent?status=205"),
        ("a", "/nocontent"),
        ("b", "/nocontent"),
        ("b", "/nocontent?status=205"),
    ] {
        let before = w.state(tab);
        let gen = w.shell.tab(tab).unwrap().nav.host_generation();
        let from = w.events.len();
        let t0 = now_ms();
        w.shell
            .navigate(
                tab,
                &url(site, &format!("{path}{}i={}", if path.contains('?') { '&' } else { '?' }, rows.len())),
                NavCause::User,
            )
            .unwrap();
        let ended = w.try_until(8.0, |w| w.shell.tab(tab).unwrap().nav.pending().is_none().then(now_ms));
        w.op(tab, json!({"op": "watch", "ms": 600}));
        let mut watched = Value::Null;
        for _ in 0..40 {
            w.run_for(100);
            watched = w.op(tab, json!({"op": "watch_result"}))["result"].clone();
            if !watched.is_null() {
                break;
            }
        }
        let colours: Vec<&str> =
            watched["samples"].as_array().map(|s| s.iter().map(colour_of).collect()).unwrap_or_default();
        let after = w.state(tab);
        let t = w.shell.tab(tab).unwrap();
        rows.push(json!({
            "to": format!("{site}{path}"),
            "ended_after_ms": ended.map(|t| t - t0),
            "commits": w.committed_since(tab, from).is_some(),
            "reported_failed": t.nav.failure().is_some(),
            "same_browsing_context": before["browsing_context"] == after["browsing_context"],
            "same_document": same_document(&before) == same_document(&after),
            "held": after["held"],
            "still_its_colour": !colours.is_empty() && colours.iter().all(|c| *c == "red"),
            "generation_unchanged": t.nav.host_generation() == gen,
            "retried": after["counts"]["navigation_replaced"],
            "address": t.nav.url(),
        }));
    }
    report("r3_no_content", json!({"rows": rows}));
    for row in &rows {
        assert!(row["ended_after_ms"].as_f64().is_some_and(|ms| ms < 2000.0), "the navigation did not end: {row}");
        assert!(
            row["same_browsing_context"] == json!(true)
                && row["same_document"] == json!(true)
                && row["still_its_colour"] == json!(true)
                && row["held"] == json!(false)
                && row["retried"].is_null(),
            "the page did not stay: {row}"
        );
        assert!(
            row["commits"] == json!(false)
                && row["reported_failed"] == json!(false)
                && row["generation_unchanged"] == json!(true),
            "{row}"
        );
        assert_eq!(row["address"], json!(url("a", "/color?c=ff0000&t=stays")));
    }
}

impl Gk {
    /// Every `axio-gecko <kind> target=T gen=G at=MS` line of the host's log, in order: (gen, at).
    fn host_lines(&self, kind: &str, target: u64) -> Vec<(u64, f64)> {
        let prefix = format!("axio-gecko {kind} ");
        let mut out = vec![];
        for line in self.host_log().lines() {
            let Some(rest) = line.strip_prefix(&prefix) else {
                continue;
            };
            let field = |name: &str| rest.split(' ').find_map(|kv| kv.strip_prefix(name)).unwrap_or("");
            if let (Ok(t), Ok(gen), Ok(at)) =
                (field("target=").parse::<u64>(), field("gen=").parse::<u64>(), field("at=").parse::<f64>())
            {
                if t == target {
                    out.push((gen, at));
                }
            }
        }
        out
    }

    fn watched(&mut self, tab: TabId) -> Value {
        let mut watched = Value::Null;
        for _ in 0..80 {
            self.run_for(100);
            watched = self.op(tab, json!({"op": "watch_result"}))["result"].clone();
            if !watched.is_null() {
                break;
            }
        }
        assert!(watched["error"].is_null() && watched["samples"].is_array(), "the sampler: {watched}");
        watched
    }
}

/// Re-check 2, problem 2 (`probe_roads.py shell204`; I3). The hold was one slot: a later
/// response took it over, and any load stop that named the held address let it go. A page
/// of site a sends its own tab to site b, whose process is not running (a new host each
/// round); when the host logs the early hold, the shell navigates the tab to an address
/// that answers 204. Site b's document was un-held 61 to 71 ms before its commit, under
/// site a's address, in 5 of 6 hosts. The parent is busy 120 ms in every 121.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r3_the_hold_stays_while_the_held_document_is_on_its_way() {
    let n: usize = std::env::var("AXIO_GK_COLD_HOSTS").ok().and_then(|v| v.parse().ok()).unwrap_or(6);
    let mut rows = vec![];
    for i in 0..n {
        let mut w = Gk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let target = w.target(tab);
        let to = url("b", &format!("/color?c=00ff00&i={i}"));
        let stage = format!("/to?c=ff0000&after=900&i={i}&to={}", to.replace('&', "%26").replace('?', "%3F"));
        w.go(tab, &url("a", &stage), NavCause::User);
        let stage_gen = w.shell.tab(tab).unwrap().nav.host_generation();
        let from = w.events.len();
        w.op(tab, json!({"op": "watch", "ms": 3200}));
        w.op(tab, json!({"op": "train", "busy_ms": 120, "idle_ms": 1, "ms": 2600}));
        let t_train = now_ms();
        // The early hold of the page's own navigation: the stage document held again.
        let held = w.try_until(6.0, |w| {
            w.host_lines("held", target).into_iter().find(|(gen, at)| *gen == stage_gen && *at > t_train).map(|x| x.1)
        });
        let Some(t_held) = held else {
            rows.push(json!({"i": i, "early_hold": false}));
            continue;
        };
        // The shell's navigation that becomes no document, right then.
        w.shell.navigate(tab, &url("b", &format!("/nocontent?i={i}")), NavCause::User).unwrap();
        let committed = w.try_until(8.0, |w| {
            (w.committed_since(tab, from).is_some() && w.shell.tab(tab).unwrap().nav.url() == to).then_some(())
        });
        let watched = w.watched(tab);
        let samples = watched["samples"].as_array().unwrap();
        let t_new = samples.iter().find(|s| colour_of(s) == "green").and_then(|s| s[0].as_f64());
        let gen = w.shell.tab(tab).unwrap().nav.host_generation();
        let t_commit =
            w.host_lines("commit", target).into_iter().find(|(g, _)| *g == gen && committed.is_some()).map(|x| x.1);
        // Let go between the early hold and the commit: a `shown` line of the stage document.
        let unheld: Vec<f64> = w
            .host_lines("shown", target)
            .into_iter()
            .filter(|(g, at)| *g == stage_gen && *at > t_held && t_commit.is_some_and(|c| *at < c))
            .map(|(_, at)| t_commit.unwrap() - at)
            .collect();
        rows.push(json!({
            "i": i, "early_hold": true, "committed": committed.is_some(),
            "new_colour_rel_commit_ms": t_commit.zip(t_new).map(|(c, t)| t - c),
            "let_go_before_commit_ms": unheld,
            "held_before_commit_ms": t_commit.map(|c| c - t_held),
            "shell_navigation_pending": w.shell.tab(tab).unwrap().nav.pending().is_some(),
        }));
    }
    let committed: Vec<&Value> = rows.iter().filter(|r| r["committed"] == json!(true)).collect();
    let exposed = committed.iter().filter(|r| r["new_colour_rel_commit_ms"].as_f64().is_some_and(|v| v < 0.0)).count();
    let let_go =
        committed.iter().filter(|r| r["let_go_before_commit_ms"].as_array().is_some_and(|a| !a.is_empty())).count();
    report(
        "r3_hold_cold",
        json!({"conditions": conditions(), "hosts": n, "committed": committed.len(), "exposed": exposed, "let_go_before_commit": let_go, "rows": rows}),
    );
    // The condition has to have been there: the page's document did commit in most hosts.
    assert!(committed.len() * 3 >= n * 2, "the page's navigation committed in only {} of {n} hosts", committed.len());
    assert_eq!(let_go, 0, "the hold was released while the held document was on its way");
    assert_eq!(exposed, 0, "site b's document was published before its commit");
    for row in &rows {
        assert_eq!(row["shell_navigation_pending"], json!(false), "the shell's 204 navigation did not end: {row}");
    }
}

/// Re-check 2, road 6 (`probe_roads.py refused`): Gecko's own error document passes none of
/// the response notifications and showed 70 to 96 ms before its commit in 4 of 6. A page of
/// site a sends its tab to a closed port; busy parent. Exposed: anything that is neither
/// the old document, nor nothing, nor a blank white tab, in the published tree before the
/// host's `commit` line.
#[test]
#[ignore = "needs AXIO_GECKO_ENGINE and AXIO_GECKO_APPS (macOS)"]
fn r3_geckos_error_document_is_held_before_its_commit() {
    let mut w = Gk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let target = w.target(tab);
    let closed = free_port();
    let mut rows = vec![];
    for i in 0..6 {
        let old = if i % 2 == 0 { ("ff0000", "red") } else { ("00ff00", "green") };
        let to = format!("http://b.localhost:{closed}/color?i={i}");
        let stage = format!("/to?c={}&after=900&i={i}&to={}", old.0, to.replace('&', "%26").replace('?', "%3F"));
        w.go(tab, &url("a", &stage), NavCause::User);
        let stage_gen = w.shell.tab(tab).unwrap().nav.host_generation();
        let from = w.events.len();
        w.op(tab, json!({"op": "watch", "ms": 2800}));
        w.op(tab, json!({"op": "train", "busy_ms": 120, "idle_ms": 1, "ms": 2200}));
        let t_train = now_ms();
        let committed = w.try_until(8.0, |w| w.committed_since(tab, from));
        assert!(committed.is_some(), "round {i}: no error document\n{}", w.diagnostics());
        let watched = w.watched(tab);
        let gen = w.shell.tab(tab).unwrap().nav.host_generation();
        let is_error = w.shell.tab(tab).unwrap().nav.error().is_some();
        let t_commit =
            w.host_lines("commit", target).into_iter().find(|(g, _)| *g == gen).map(|x| x.1).expect("commit line");
        let other = watched["samples"].as_array().unwrap().iter().find_map(|s| {
            let v = |i: usize| s[i].as_f64().unwrap_or(0.0);
            let white = v(1) > 240.0 && v(2) > 240.0 && v(3) > 240.0;
            (v(4) >= 128.0 && colour_of(s) != old.1 && !white).then(|| (v(0), format!("{},{},{}", v(1), v(2), v(3))))
        });
        let held =
            w.host_lines("held", target).into_iter().find(|(g, at)| *g == stage_gen && *at > t_train && *at < t_commit);
        rows.push(json!({
            "i": i, "error_document": is_error,
            "error_page_seen": other.is_some(), "its_colour": other.as_ref().map(|o| o.1.clone()),
            "rel_commit_ms": other.as_ref().map(|o| o.0 - t_commit),
            "held_before_commit_ms": held.map(|h| t_commit - h.1),
        }));
        w.run_for(200);
    }
    let exposed = rows.iter().filter(|r| r["rel_commit_ms"].as_f64().is_some_and(|v| v < 0.0)).count();
    let held = rows.iter().filter(|r| r["held_before_commit_ms"].is_number()).count();
    report(
        "r3_error_document",
        json!({"rounds": rows.len(), "exposed": exposed, "held_before_the_commit": held, "rows": rows}),
    );
    for row in &rows {
        assert_eq!(row["error_document"], json!(true), "{row}");
    }
    assert_eq!(exposed, 0, "the error document was published before its commit");
    assert_eq!(held, rows.len(), "no hold before the error document's commit");
}
