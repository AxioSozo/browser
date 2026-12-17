//! The macOS WebKit host (`native/webkit-host/mac-remote`, `axio_wk_host`) under the shell's
//! supervisor and this compositor, headless: the host speaks `axio-control/1` natively,
//! presents through the remote layer (contract §17a), and every window of it stays off every
//! display. Pages come only from the local test server (`tests/server.py`, loopback, names
//! under `.localhost`). Each test prints its numbers as `WKM1 {json}` lines on stderr.
//!
//!   native/webkit-host/mac-remote/build.sh OUT
//!   AXIO_WK_BUILD=OUT cargo test -p native-compositor --test webkit -- --ignored --test-threads=1 --nocapture
//!
//! `AXIO_WK_BUILD_ID` must match the build's (`build.sh` prints it; default `webkit-mac-dev`).
#![cfg(target_os = "macos")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use native_compositor::scene::{is_cover, Geometry};
use native_compositor::{Compositor, Config};
use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::Presentation;
use native_engine::supervisor::write_pin;
use native_engine::{Command, HostSpec, SlotKey, SupervisorConfig};
use native_shell::{NavCause, Panel, Shell, ShellConfig, ShellEvent, TabId};
use serde_json::{json, Value};

const GEOMETRY: Geometry = Geometry { width: 480, height: 360, scale_120: 120 };

extern "C" {
    fn clock_gettime_nsec_np(clock: u32) -> u64;
}

fn now_ms() -> f64 {
    const CLOCK_UPTIME_RAW: u32 = 8; // <time.h>: the host's clock too (AXNowMs)
                                     // SAFETY: plain clock read.
    unsafe { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) as f64 / 1e6 }
}

fn report(what: &str, value: Value) {
    eprintln!("WKM1 {}", json!({"test": what, "result": value}));
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn scratch(what: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("axio-wk-{}-{what}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

fn build_dir() -> PathBuf {
    PathBuf::from(std::env::var("AXIO_WK_BUILD").expect("AXIO_WK_BUILD: the output folder of build.sh"))
}

fn build_id(variant: &str) -> String {
    let base = std::env::var("AXIO_WK_BUILD_ID").unwrap_or_else(|_| "webkit-mac-dev".into());
    if variant == "test" {
        format!("{base}-test")
    } else {
        base
    }
}

/// The test server, once per run.
struct Server {
    _child: Child,
    /// Closed when this process ends: the server then ends too.
    _stdin: std::process::ChildStdin,
    port: u16,
}

fn server() -> u16 {
    static SERVER: OnceLock<Server> = OnceLock::new();
    SERVER
        .get_or_init(|| {
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            let script =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/webkit-host/mac-remote/tests/server.py");
            let mut child = std::process::Command::new("python3")
                .arg("-I")
                .arg(&script)
                .arg(port.to_string())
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
            Server { _child: child, _stdin: stdin, port }
        })
        .port
}

fn url(host: &str, path: &str) -> String {
    format!("http://{host}.localhost:{}{path}", server())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sandbox {
    Off,
    DenyList,
    Strict,
}

#[derive(Clone, Debug)]
struct Opts {
    build: &'static str,
    variant: Variant,
    sandbox: Sandbox,
    require_sandbox: bool,
    allow_test: bool,
    extra: Vec<String>,
}

impl Opts {
    fn test() -> Opts {
        Opts {
            build: "test",
            variant: Variant::Test,
            sandbox: Sandbox::DenyList,
            require_sandbox: true,
            allow_test: true,
            extra: vec![],
        }
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // in the diagnostics
struct Frame {
    start: f64,
    t: f64,
    selected: Option<TabId>,
    covered: bool,
    address: String,
    remote: Option<u32>,
    center: u32,
    cover_pixel: bool,
}

struct Wk {
    shell: Shell,
    c: Compositor,
    slot: SlotKey,
    dir: PathBuf,
    test_dir: PathBuf,
    log: PathBuf,
    events: Vec<(f64, ShellEvent)>,
    frames: Vec<Frame>,
    rid: u64,
}

fn rgb(px: u32) -> (u8, u8, u8) {
    ((px >> 16) as u8, (px >> 8) as u8, px as u8)
}

fn near(a: (u8, u8, u8), b: (u8, u8, u8)) -> bool {
    let d = |x: u8, y: u8| (x as i32 - y as i32).abs() <= 24;
    d(a.0, b.0) && d(a.1, b.1) && d(a.2, b.2)
}

fn hex(c: &str) -> (u8, u8, u8) {
    let v = u32::from_str_radix(c, 16).unwrap();
    ((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

impl Wk {
    fn new(opts: Opts) -> Wk {
        let dir = scratch("wk");
        let test_dir = dir.join("results");
        let downloads = dir.join("downloads");
        fs::create_dir_all(&test_dir).unwrap();
        fs::create_dir_all(&downloads).unwrap();
        let mut args: Vec<String> = vec!["--profile".into(), "{profile}".into(), "--offscreen".into()];
        let content = GEOMETRY.content();
        args.extend(["--view".into(), content.width.to_string(), content.height.to_string()]);
        args.extend(["--download-dir".into(), downloads.display().to_string()]);
        if opts.build == "test" {
            args.extend(["--test-dir".into(), test_dir.display().to_string()]);
        }
        match opts.sandbox {
            Sandbox::Off => args.push("--no-sandbox".into()),
            Sandbox::DenyList => {}
            Sandbox::Strict => args.extend([
                "--sandbox-profile".into(),
                "strict".into(),
                "--loopback-port".into(),
                server().to_string(),
            ]),
        }
        args.extend(opts.extra.iter().cloned());
        let arguments: Vec<&str> = args.iter().map(String::as_str).collect();
        let pin = dir.join("pin.json");
        write_pin(
            &pin,
            "webkit",
            opts.variant,
            &build_id(opts.build),
            &[build_dir().join(opts.build)],
            (0, "axio_wk_host"),
            &arguments,
            &[],
            &ProfileFiles { remove: vec![], write: Default::default() },
        )
        .unwrap();
        let log = dir.join("host.log");
        let config = ShellConfig {
            supervisor: SupervisorConfig {
                hello_deadline: Duration::from_secs(10),
                allow_test_hosts: opts.allow_test,
                surface_channels: true,
                ..SupervisorConfig::default()
            },
            ..ShellConfig::default()
        };
        let mut shell = Shell::new(config);
        let slot = SlotKey { engine: "webkit".into(), identity: 1 };
        shell.configure_slot(
            slot.clone(),
            HostSpec {
                pin,
                profile: dir.join("profile"),
                require_sandbox: opts.require_sandbox,
                presentation: Presentation::RemoteLayer,
                log: Some(log.clone()),
            },
        );
        let backend = native_compositor::mac::CaLayer::new(&GEOMETRY, true).expect("CALayer offscreen backend");
        let c = Compositor::new(Box::new(backend), Config { geometry: GEOMETRY, ..Config::default() }, &mut shell);
        assert!(c.remote_layer().is_ok(), "remote-layer self-test: {:?}", c.remote_layer());
        Wk { shell, c, slot, dir, test_dir, log, events: vec![], frames: vec![], rid: 0 }
    }

    fn step(&mut self) {
        let start = now_ms();
        let events = self.c.frame(&mut self.shell);
        let t = now_ms();
        for e in events {
            self.events.push((t, e));
        }
        let r = self.c.last_report().cloned().unwrap_or_default();
        let (center, cover_pixel) = match self.c.readback() {
            Some(image) => {
                let content = GEOMETRY.content();
                let px = image.at(
                    GEOMETRY.physical(content.x + content.width / 2),
                    GEOMETRY.physical(content.y + content.height / 2),
                );
                (px, is_cover(px))
            }
            None => (0, false),
        };
        self.frames.push(Frame {
            start,
            t,
            selected: r.selected,
            covered: r.covered,
            address: r.address,
            remote: r.remote,
            center,
            cover_pixel,
        });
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

    fn try_until<T>(&mut self, secs: f64, mut done: impl FnMut(&Wk) -> Option<T>) -> Option<T> {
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
    fn until<T>(&mut self, secs: f64, what: &str, done: impl FnMut(&Wk) -> Option<T>) -> T {
        match self.try_until(secs, done) {
            Some(v) => v,
            None => panic!("timed out: {what}\n{}", self.diagnostics()),
        }
    }

    fn diagnostics(&self) -> String {
        let tabs: Vec<_> = self
            .shell
            .tabs()
            .map(|t| {
                (t.id, t.binding, t.cover.covered(), t.panel.clone(), t.nav.url().to_owned(), t.nav.host_generation())
            })
            .collect();
        let log = fs::read_to_string(&self.log).unwrap_or_default();
        let tail: Vec<&str> = log.lines().rev().take(30).collect();
        format!(
            "events: {:?}\ntabs: {:?}\nlast frame: {:?}\nerrors: {:?}\nhost log (newest first): {:#?}",
            self.events.iter().rev().take(20).collect::<Vec<_>>(),
            tabs,
            self.frames.last(),
            self.c.errors(),
            tail
        )
    }

    fn target(&self, tab: TabId) -> u64 {
        self.shell.tab(tab).and_then(|t| t.binding).map(|b| b.target).unwrap_or(0)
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

    fn fault_since(&self, tab: TabId, from: usize) -> Option<(f64, String)> {
        self.events[from..].iter().find_map(|(t, e)| match e {
            ShellEvent::TabFault { tab: x, reason } if *x == tab => Some((*t, reason.clone())),
            _ => None,
        })
    }

    /// Open and wait until shown uncovered: (open → uncover ms).
    fn open_shown(&mut self, url: &str) -> (TabId, f64) {
        let from = self.events.len();
        let t0 = now_ms();
        let tab = self.open(url);
        let t = self.until(20.0, "first uncover", |w| w.uncovered_since(tab, from));
        (tab, t - t0)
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
        self.until(15.0, &format!("result of {op}"), |w| w.result(rid))
    }

    /// The `value` of a hook's answer: a JSON text of a one-element array.
    fn op_value(&mut self, tab: TabId, op: Value) -> Value {
        let answer = self.op(tab, op);
        let text = answer["value"].as_str().unwrap_or("[null]").to_owned();
        serde_json::from_str::<Value>(&text).ok().and_then(|v| v.get(0).cloned()).unwrap_or(Value::Null)
    }

    fn processes(&mut self, tab: TabId) -> Vec<i32> {
        let p = self.op(tab, json!({"op": "processes"}));
        let p = &p["processes"];
        let mut pids = vec![p["host"].as_i64().unwrap_or(0) as i32];
        for c in p["content"].as_array().cloned().unwrap_or_default() {
            pids.push(c["pid"].as_i64().unwrap_or(0) as i32);
        }
        for k in ["network", "gpu"] {
            if let Some(pid) = p[k].as_i64() {
                pids.push(pid as i32);
            }
        }
        pids.retain(|p| *p > 0);
        pids
    }

    /// `first_paint` lines of the host's log: gen → (signal, at ms).
    fn first_paints(&self) -> BTreeMap<u64, (String, f64)> {
        let mut out = BTreeMap::new();
        for line in fs::read_to_string(&self.log).unwrap_or_default().lines() {
            let Some(rest) = line.strip_prefix("axio-wk first_paint ") else { continue };
            let field = |name: &str| rest.split(' ').find_map(|kv| kv.strip_prefix(name)).unwrap_or("");
            if let Ok(gen) = field("gen=").parse::<u64>() {
                out.insert(gen, (field("signal=").to_owned(), field("at=").parse().unwrap_or(0.0)));
            }
        }
        out
    }

    /// `axio-wk <kind> target=T gen=G at=MS` lines of the host's log: (target, gen) → at.
    fn host_times(&self, kind: &str) -> BTreeMap<(u64, u64), f64> {
        let mut out = BTreeMap::new();
        let prefix = format!("axio-wk {kind} ");
        for line in fs::read_to_string(&self.log).unwrap_or_default().lines() {
            let Some(rest) = line.strip_prefix(&prefix) else { continue };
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
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .rfind(|l| l.starts_with("axio-wk hello"))
            .unwrap_or("")
            .to_owned()
    }
}

impl Drop for Wk {
    fn drop(&mut self) {
        let tabs: Vec<TabId> = self.shell.tabs().map(|t| t.id).collect();
        for tab in tabs {
            self.shell.close_tab(tab);
        }
        self.shell.stop_idle_hosts();
        let end = Instant::now() + Duration::from_secs(5);
        while !self.shell.supervisor().hosts().is_empty() && Instant::now() < end {
            self.shell.tick();
            self.shell.wait(Duration::from_millis(10));
        }
        // This run's WebKit store (named in the profile; created by this run).
        if let Ok(id) = fs::read_to_string(self.dir.join("profile/webkit-store-id")) {
            let id = id.trim();
            if id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
                if let Ok(home) = std::env::var("HOME") {
                    // The store, and the cache folder the helper's sandbox setup makes beside it.
                    let home = Path::new(&home);
                    for root in [
                        "Library/WebKit/dev.axiosozo.native.webkit-host/WebsiteDataStore",
                        "Library/Caches/dev.axiosozo.native.webkit-host/WebKit/WebsiteDataStore",
                    ] {
                        for name in [id.to_owned(), id.to_lowercase()] {
                            let _ = fs::remove_dir_all(home.join(root).join(name));
                        }
                    }
                }
            }
        }
        if std::env::var("AXIO_WK_KEEP").is_err() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// One navigation, watched from both sides: the host samples what it publishes (`watch_layer`,
/// every 2 ms on its own clock) while the shell records when its cover went and what it
/// showed. `old`/`new`: the page colours before and after.
#[derive(Debug, Default)]
struct Watched {
    commit_ms: f64,
    first_paint_ms: f64,
    signal: String,
    uncover_ms: f64,
    /// Samples from the shell's uncover to the host's next commit (or the end of the watch):
    /// of the new page, of the old page, of neither, blank.
    new_after: usize,
    old_after: usize,
    other_after: usize,
    blank_after: usize,
    /// Published samples between the host's commit (its hold) and its commit_ack.
    shown_while_held: usize,
    /// The host showed the tree no earlier than the refresh that sent commit_ack.
    ack_order_ok: bool,
    /// The compositor's own read-back showed the page colour (CARenderer renders the remote layer).
    readback_saw_page: bool,
}

enum How<'a> {
    Navigate(&'a str),
    Reload,
    Op(Value),
    /// The product's Back (`true`) or Forward: `Shell::history`, no test hook.
    History(bool),
}

impl Wk {
    fn watched(
        &mut self,
        tab: TabId,
        how: How,
        expect_url: Option<&str>,
        new: Option<(u8, u8, u8)>,
        old: Option<(u8, u8, u8)>,
        busy_ms: u64,
    ) -> Watched {
        self.op(tab, json!({"op": "watch_layer", "ms": 1500, "every": 2}));
        let from = self.events.len();
        let frames_from = self.frames.len();
        let gen_before = self.shell.tab(tab).unwrap().nav.host_generation();
        let t0 = now_ms();
        match how {
            How::Navigate(u) => self.shell.navigate(tab, u, NavCause::User).unwrap(),
            How::Reload => self.shell.reload(tab, NavCause::User).unwrap(),
            How::History(back) => assert!(self.shell.history(tab, back), "history: no live document"),
            How::Op(op) => {
                self.send_op(tab, op);
            }
        }
        if busy_ms > 0 {
            // The shell is busy (no refresh, nothing read) while the host commits.
            std::thread::sleep(Duration::from_millis(busy_ms));
        }
        let (t_commit, gen) =
            self.until(20.0, "commit", |w| w.committed_since(tab, from).filter(|(_, g)| *g > gen_before));
        let t_uncover = self.until(20.0, "uncover after commit", |w| {
            let ok = expect_url.is_none_or(|u| w.shell.tab(tab).unwrap().nav.url() == u);
            if !ok {
                return None;
            }
            w.events[from..].iter().find_map(|(t, e)| {
                matches!(e, ShellEvent::Uncovered { tab: x } if *x == tab && *t >= t_commit).then_some(*t)
            })
        });
        self.run_for(300);
        let samples = self.op_value(tab, json!({"op": "watch_result"}));
        let samples: Vec<Vec<f64>> = samples
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|s| {
                s.as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|v| v.as_f64().unwrap_or(if v == &json!(true) { 1.0 } else { 0.0 }))
                    .collect()
            })
            .collect();
        let mut w = Watched { commit_ms: t_commit - t0, uncover_ms: t_uncover - t0, ..Watched::default() };
        if let Some((signal, at)) = self.first_paints().get(&gen) {
            w.signal = signal.clone();
            w.first_paint_ms = at - t0;
        }
        let target = self.target(tab);
        let commits = self.host_times("commit");
        let shown = self.host_times("shown");
        let held_at = commits.get(&(target, gen)).copied().unwrap_or(f64::NAN);
        let next_commit = commits.get(&(target, gen + 1)).copied().unwrap_or(f64::INFINITY);
        let shown_at = shown.get(&(target, gen)).copied().unwrap_or(f64::NAN);
        // The refresh that applied the commit sent commit_ack at its end: its start bounds it.
        let ack_frame =
            self.frames[frames_from..].iter().find(|f| f.t >= t_commit).map(|f| f.start).unwrap_or(t_commit);
        w.ack_order_ok = shown_at >= ack_frame - 1.0 && shown_at >= held_at;
        for s in &samples {
            if s.len() < 6 {
                continue;
            }
            let (t, c, alpha, published) = (s[0], (s[1] as u8, s[2] as u8, s[3] as u8), s[4], s[5] > 0.5);
            if t >= held_at && t < shown_at && published {
                w.shown_while_held += 1;
            }
            if t >= t_uncover && t < next_commit {
                if !published || alpha < 0.5 {
                    w.blank_after += 1;
                } else if new.is_some_and(|n| near(c, n)) {
                    w.new_after += 1;
                } else if old.is_some_and(|o| near(c, o)) {
                    w.old_after += 1;
                } else if new.is_none() {
                    w.new_after += 1;
                } else {
                    w.other_after += 1;
                }
            }
        }
        w.readback_saw_page =
            new.is_some_and(|n| self.frames[frames_from..].iter().any(|f| !f.covered && near(rgb(f.center), n)));
        w
    }
}

fn summary(rows: &[Watched]) -> Value {
    let mut uncover: Vec<f64> = rows.iter().map(|w| w.uncover_ms - w.commit_ms).collect();
    uncover.sort_by(f64::total_cmp);
    json!({
        "n": rows.len(),
        "commit_to_uncover_ms": {"min": uncover.first(), "median": uncover.get(uncover.len() / 2), "max": uncover.last()},
        "old_after_uncover": rows.iter().map(|w| w.old_after).sum::<usize>(),
        "blank_after_uncover": rows.iter().map(|w| w.blank_after).sum::<usize>(),
        "other_after_uncover": rows.iter().map(|w| w.other_after).sum::<usize>(),
        "new_after_uncover": rows.iter().map(|w| w.new_after).sum::<usize>(),
        "shown_while_held": rows.iter().map(|w| w.shown_while_held).sum::<usize>(),
        "ack_order_ok": rows.iter().filter(|w| w.ack_order_ok).count(),
        "signals": rows.iter().map(|w| w.signal.clone()).collect::<Vec<_>>(),
        "readback_saw_page": rows.iter().filter(|w| w.readback_saw_page).count(),
    })
}

fn load_avg() -> String {
    std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

// ---- the tests ----

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn smoke_sandboxed_host_presents_through_the_remote_layer() {
    let mut w = Wk::new(Opts::test());
    let (tab, open_ms) = w.open_shown(&url("a", "/color?c=ff0000"));
    let t = w.shell.tab(tab).unwrap();
    assert!(t.layer.is_some(), "no layer event");
    assert_eq!(t.nav.url(), url("a", "/color?c=ff0000"));
    let layer = format!("{:?}", t.layer);
    let remote = w.frames.last().unwrap().remote;
    assert!(remote.is_some(), "the scene names no remote context");
    let pids = w.processes(tab);
    let hello = w.hello_line();
    report(
        "smoke",
        json!({"open_to_uncover_ms": open_ms, "layer": layer, "pids": pids, "hello": hello, "load": load_avg()}),
    );
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn navigations_hold_until_ack_and_uncover_on_the_new_page() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let pages = [("a", "00ff00"), ("b", "0000ff"), ("b", "ff00ff"), ("c", "ffff00"), ("a", "00ffff"), ("c", "ff0000")];
    let mut rows = vec![];
    let mut old = hex("ff0000");
    for round in 0..2 {
        for (host, c) in pages {
            let u = url(host, &format!("/color?c={c}&r={round}"));
            rows.push(w.watched(tab, How::Navigate(&u), Some(&u), Some(hex(c)), Some(old), 0));
            old = hex(c);
        }
    }
    let quiet = summary(&rows);
    // A busy shell: 300 ms without a refresh while the host commits.
    let mut busy = vec![];
    for (i, (host, c)) in pages.iter().enumerate() {
        let u = url(host, &format!("/color?c={c}&busy={i}"));
        busy.push(w.watched(tab, How::Navigate(&u), Some(&u), Some(hex(c)), Some(old), 300));
        old = hex(c);
    }
    let busy_s = summary(&busy);
    report("hold", json!({"quiet": quiet, "busy_shell": busy_s, "load": load_avg()}));
    for r in rows.iter().chain(&busy) {
        assert_eq!(r.old_after, 0, "old page under the new address: {r:?}");
        assert_eq!(r.shown_while_held, 0, "shown before commit_ack: {r:?}");
        assert!(r.ack_order_ok, "host showed before the ack's refresh: {r:?}");
    }
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn a_heavy_page_uncovers_on_its_own_pixels() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let mut rows = vec![];
    for i in 0..3 {
        let u = url("b", &format!("/late?n=400000&i={i}"));
        rows.push(w.watched(tab, How::Navigate(&u), Some(&u), Some(hex("0000ff")), Some(hex("ff0000")), 0));
        let back = url("a", &format!("/color?c=ff0000&i={i}"));
        w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("ff0000")), Some(hex("0000ff")), 0);
    }
    report("heavy", summary(&rows));
    for r in &rows {
        assert_eq!(r.old_after, 0, "{r:?}");
    }
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn p1_reload_and_history_each_get_their_own_first_paint() {
    let mut w = Wk::new(Opts::test());
    let red = url("a", "/color?c=ff0000");
    let (tab, _) = w.open_shown(&red);
    let mut reload = vec![];
    for i in 0..3 {
        reload.push(w.watched(tab, How::Reload, Some(&red), Some(hex("ff0000")), None, 0));
        let g = url("b", &format!("/color?c=00ff00&i={i}"));
        reload.push(w.watched(tab, How::Navigate(&g), Some(&g), Some(hex("00ff00")), Some(hex("ff0000")), 0));
        reload.push(w.watched(tab, How::Navigate(&red), Some(&red), Some(hex("ff0000")), Some(hex("00ff00")), 0));
    }
    // History (WebKit's own back/forward: the page's history, nav 0 for the shell).
    let blue = url("b", "/color?c=0000ff");
    w.watched(tab, How::Navigate(&blue), Some(&blue), Some(hex("0000ff")), Some(hex("ff0000")), 0);
    let mut history = vec![];
    for _ in 0..3 {
        history.push(w.watched(
            tab,
            How::Op(json!({"op": "history", "args": {"op": "back"}})),
            Some(&red),
            Some(hex("ff0000")),
            Some(hex("0000ff")),
            0,
        ));
        history.push(w.watched(
            tab,
            How::Op(json!({"op": "history", "args": {"op": "forward"}})),
            Some(&blue),
            Some(hex("0000ff")),
            Some(hex("ff0000")),
            0,
        ));
    }
    // The same through the product command the toolbar and Cmd-[ / Cmd-] send.
    for _ in 0..2 {
        history.push(w.watched(tab, How::History(true), Some(&red), Some(hex("ff0000")), Some(hex("0000ff")), 0));
        history.push(w.watched(tab, How::History(false), Some(&blue), Some(hex("0000ff")), Some(hex("ff0000")), 0));
    }
    report("p1_reload_history", json!({"reload": summary(&reload), "history": summary(&history)}));
    for r in reload.iter().chain(&history) {
        assert_eq!(r.old_after, 0, "{r:?}");
    }
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn p1_a_failed_load_leaves_the_old_document_and_the_next_one_uncovers() {
    let mut w = Wk::new(Opts::test());
    let red = url("a", "/color?c=ff0000");
    let (tab, _) = w.open_shown(&red);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut rows = vec![];
    for i in 0..3 {
        let from = w.events.len();
        let gen = w.shell.tab(tab).unwrap().nav.host_generation();
        let bad = format!("http://a.localhost:{closed}/nothing?i={i}");
        let t0 = now_ms();
        w.shell.navigate(tab, &bad, NavCause::User).unwrap();
        // The load fails before a commit: the record goes back to the committed document.
        let settled = w.until(10.0, "failure settles", |w| {
            let t = w.shell.tab(tab).unwrap();
            (t.nav.pending().is_none() && t.nav.failure().is_some()).then_some(now_ms())
        });
        w.run_for(300);
        let t = w.shell.tab(tab).unwrap();
        let after = (t.nav.url().to_owned(), t.nav.host_generation(), t.cover.covered(), t.panel.clone());
        let committed = w.committed_since(tab, from);
        rows.push(json!({"fail_ms": settled - t0, "url": after.0, "gen_same": after.1 == gen, "covered": after.2, "panel": format!("{:?}", after.3), "commit": committed.is_some()}));
        assert_eq!(after.0, red, "the address left the committed document");
        assert!(committed.is_none(), "WebKit committed a failed load");
        assert!(!after.2, "the old document is covered after a failed load");
        let g = url("b", &format!("/color?c=00ff00&i={i}"));
        let ok = w.watched(tab, How::Navigate(&g), Some(&g), Some(hex("00ff00")), Some(hex("ff0000")), 0);
        assert_eq!(ok.old_after, 0);
        w.watched(tab, How::Navigate(&red), Some(&red), Some(hex("ff0000")), Some(hex("00ff00")), 0);
    }
    report("p1_error", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn p5_a_page_that_reloads_itself_or_goes_back() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    // location.reload() after 300 ms, forever: three of its commits, each uncovered.
    let act = url("b", "/act?do=reload&ms=300&c=8080ff");
    let first = w.watched(tab, How::Navigate(&act), Some(&act), Some(hex("8080ff")), Some(hex("ff0000")), 0);
    let mut reloads = vec![first];
    for _ in 0..2 {
        // Started by the page: nothing to send, the watch catches the next commit.
        reloads.push(w.watched(
            tab,
            How::Op(json!({"op": "processes"})),
            Some(&act),
            Some(hex("8080ff")),
            Some(hex("8080ff")),
            0,
        ));
    }
    let green = url("a", "/color?c=00ff00");
    w.watched(tab, How::Navigate(&green), Some(&green), Some(hex("00ff00")), Some(hex("8080ff")), 0);
    let back = url("b", "/act?do=back&ms=1500&c=8080ff");
    w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("8080ff")), Some(hex("00ff00")), 0);
    let went_back =
        w.watched(tab, How::Op(json!({"op": "processes"})), Some(&green), Some(hex("00ff00")), Some(hex("8080ff")), 0);
    report("p5", json!({"page_reload": summary(&reloads), "page_back": summary(std::slice::from_ref(&went_back))}));
    for r in reloads.iter().chain([&went_back]) {
        assert_eq!(r.old_after, 0, "{r:?}");
    }
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn p6_pages_that_paint_nothing_of_their_own() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let white = hex("ffffff");
    let cases = [
        ("empty_same_site", url("a", "/empty"), white),
        ("empty_cross_site", url("b", "/empty"), white),
        ("about_blank", "about:blank".to_owned(), white),
        (
            "frame_only_cross_site",
            url("a", &format!("/frameonly?to={}", url("b", "/imgpage?s=0%26c=00ff00"))),
            hex("00ff00"),
        ),
        ("frame_only_animated", url("a", &format!("/frameonly?to={}", url("c", "/color?c=0000ff"))), hex("0000ff")),
    ];
    let mut rows = BTreeMap::new();
    for (name, u, colour) in &cases {
        let mut runs = vec![];
        for i in 0..3 {
            let back = url("a", &format!("/color?c=ff0000&from={name}{i}"));
            w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("ff0000")), None, 0);
            runs.push(w.watched(tab, How::Navigate(u), Some(u), Some(*colour), Some(hex("ff0000")), 0));
        }
        let mut s = summary(&runs);
        s["host_first_paint_after_commit_ms"] =
            json!(runs.iter().map(|r| r.first_paint_ms - r.commit_ms).collect::<Vec<_>>());
        rows.insert(*name, s);
    }
    report("p6", json!(rows));
    for (name, row) in &rows {
        assert_eq!(row["old_after_uncover"], json!(0), "{name}: {row}");
    }
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn p7_a_frame_whose_image_is_slow_or_never_comes() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let mut rows = BTreeMap::new();
    for (name, s) in [("own_image_3s", None), ("frame_image_3s", Some("3")), ("frame_image_never", Some("30"))] {
        let u = match s {
            None => url("b", "/imgpage?s=3&c=00ff00"),
            Some(s) => url("a", &format!("/frameonly?to={}", url("b", &format!("/imgpage?s={s}%26c=00ff00")))),
        };
        let back = url("a", &format!("/color?c=ff0000&from={name}"));
        w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("ff0000")), None, 0);
        let r = w.watched(tab, How::Navigate(&u), Some(&u), Some(hex("00ff00")), Some(hex("ff0000")), 0);
        let mut row = summary(std::slice::from_ref(&r));
        row["host_first_paint_after_commit_ms"] = json!(r.first_paint_ms - r.commit_ms);
        rows.insert(name, row);
    }
    report("p7_slow_frame", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn p7_pages_that_rename_themselves_early() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let mut rows = BTreeMap::new();
    for how in ["head", "script", "dcl", "load", "timer"] {
        for (site, host) in [("same_site", "a"), ("cross_site", "b")] {
            let mut ok = 0;
            let mut ms = vec![];
            for push in [false, true] {
                let back = url("a", &format!("/color?c=ff0000&h={how}"));
                w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("ff0000")), None, 0);
                let u = url(host, &format!("/early?how={how}{}", if push { "&push=1" } else { "" }));
                let from = w.events.len();
                w.shell.navigate(tab, &u, NavCause::User).unwrap();
                let commit = w.until(10.0, "commit", |w| w.committed_since(tab, from));
                if let Some(t) = w.try_until(5.0, |w| w.uncovered_since(tab, from)) {
                    ok += 1;
                    ms.push(t - commit.0);
                }
                w.run_for(200);
                let renamed = w.shell.tab(tab).unwrap().nav.url().contains("/early-renamed");
                assert!(
                    renamed || how == "load",
                    "the shell missed the rename ({how}, {site}): {}",
                    w.shell.tab(tab).unwrap().nav.url()
                );
            }
            rows.insert(format!("{how}_{site}"), json!({"uncovered": ok, "of": 2, "commit_to_uncover_ms": ms}));
        }
    }
    report("p7_rename", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn p7_addresses_over_the_limit_end_only_their_tab() {
    let mut w = Wk::new(Opts::test());
    let mut rows = BTreeMap::new();
    // The page goes to, pushes, or is redirected to an address of 9,000 characters.
    for (name, path) in
        [("page_go", "/longgo?n=9000"), ("page_push", "/longgo?n=9000&how=push"), ("redirect", "/longredir?n=9000")]
    {
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let from = w.events.len();
        let u = url("a", path);
        let t0 = now_ms();
        let _ = w.shell.navigate(tab, &u, NavCause::User);
        let fault = w.try_until(10.0, |w| w.fault_since(tab, from));
        let host_ok = w.failed_since(from).is_none();
        let t = w.shell.tab(tab).unwrap();
        rows.insert(
            name,
            json!({"fault": fault.as_ref().map(|f| f.1.clone()), "fault_ms": fault.as_ref().map(|f| f.0 - t0),
                   "host_alive": host_ok, "panel": format!("{:?}", t.panel), "url_len": t.nav.url().len()}),
        );
        assert_eq!(fault.map(|f| f.1), Some("url_too_long".to_owned()), "{name}");
        assert!(host_ok, "the host ended for one tab's address ({name})");
        w.shell.close_tab(tab);
    }
    // Exactly 8,192: an ordinary page.
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let exact = url("a", "/longgo?n=8192");
    let from = w.events.len();
    w.shell.navigate(tab, &exact, NavCause::User).unwrap();
    let ok = w.try_until(10.0, |w| {
        let t = w.shell.tab(tab).unwrap();
        (t.nav.url().len() == 8192 && w.uncovered_since(tab, from).is_some()).then_some(())
    });
    rows.insert("exactly_8192", json!({"uncovered": ok.is_some(), "fault": w.fault_since(tab, from).map(|f| f.1)}));
    // The shell's own address over the limit.
    let long = format!("{}{}", url("a", "/color?c=00ff00&pad="), "p".repeat(9000));
    let from = w.events.len();
    let sent = w.shell.navigate(tab, &long, NavCause::User);
    w.run_for(1000);
    rows.insert(
        "shell_navigate_9000",
        json!({"navigate": format!("{sent:?}"), "fault": w.fault_since(tab, from).map(|f| f.1), "host_failed": w.failed_since(from).map(|f| f.1),
               "url_len": w.shell.tab(tab).map(|t| t.nav.url().len()), "pending": w.shell.tab(tab).map(|t| t.nav.pending().is_some()),
               "failure": w.shell.tab(tab).map(|t| format!("{:?}", t.nav.failure())), "covered": w.shell.tab(tab).map(|t| t.cover.covered())}),
    );
    report("p7_long_address", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn i1_a_dead_or_stalled_host() {
    let mut rows = BTreeMap::new();
    // SIGKILL, then the user's reload.
    {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let from = w.events.len();
        let t0 = now_ms();
        // SAFETY: the test's own host.
        unsafe { libc::kill(w.host_pid(tab), libc::SIGKILL) };
        let (t, reason) = w.until(10.0, "host failure", |w| w.failed_since(from));
        w.until(10.0, "reaped", |w| w.shell.tab(tab).unwrap().binding.is_none().then_some(()));
        w.run_for(500);
        let panel = w.shell.tab(tab).unwrap().panel.clone();
        let from2 = w.events.len();
        let t1 = now_ms();
        // Accepted at once: while the old host is reaped the reload waits for it.
        let mut reload = w.shell.reload(tab, NavCause::User);
        for _ in 0..50 {
            if reload.is_ok() {
                break;
            }
            w.run_for(100);
            reload = w.shell.reload(tab, NavCause::User);
        }
        let back = w.try_until(15.0, |w| w.uncovered_since(tab, from2));
        rows.insert(
            "sigkill",
            json!({"detect_ms": t - t0, "reason": reason, "panel": format!("{panel:?}"), "reload": format!("{reload:?}"), "reload_to_uncover_ms": back.map(|b| b - t1)}),
        );
        assert!(back.is_some(), "the user's reload did not bring the tab back");
    }
    // A wedged UI thread: 3 s (a notice, no kill) and 7 s (killed).
    for ms in [3000u64, 7000] {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let from = w.events.len();
        let t0 = now_ms();
        w.send_op(tab, json!({"op": "stall", "ms": ms}));
        let quiet = w.try_until(ms as f64 / 1000.0 + 1.0, |w| w.shell.tab(tab).unwrap().quiet.then_some(now_ms()));
        let failed = w.try_until(if ms > 6000 { 6.0 } else { 2.0 }, |w| w.failed_since(from));
        w.run_for(500);
        rows.insert(
            if ms > 6000 { "stall_7s" } else { "stall_3s" },
            json!({"quiet_notice_ms": quiet.map(|q| q - t0), "failed": failed.as_ref().map(|f| f.1.clone()), "failed_ms": failed.map(|f| f.0 - t0),
                   "quiet_now": w.shell.tab(tab).map(|t| t.quiet)}),
        );
    }
    // The content process dies; the host lives.
    {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let from = w.events.len();
        let t0 = now_ms();
        // By pid: WebKit's `_killWebContentProcess` reports no crash (M0 finding 22).
        let procs = w.op(tab, json!({"op": "processes"}));
        let victim = procs["processes"]["content"][0]["pid"].as_i64().unwrap_or(0) as i32;
        assert!(victim > 0, "{procs}");
        // SAFETY: the test's own host's content process.
        let killed = unsafe { libc::kill(victim, libc::SIGKILL) };
        let crashed =
            w.try_until(10.0, |w| (w.shell.tab(tab).unwrap().panel == Some(Panel::Crashed)).then_some(now_ms()));
        let from2 = w.events.len();
        let t1 = now_ms();
        let reload = w.shell.reload(tab, NavCause::User);
        let back = w.try_until(10.0, |w| w.uncovered_since(tab, from2));
        let _ = reload;
        rows.insert(
            "content_crash",
            json!({"kill": killed, "panel": format!("{:?}", w.shell.tab(tab).map(|t| t.panel.clone())), "events": format!("{:?}", &w.events[from..]),
                   "panel_ms": crashed.map(|c| c - t0), "host_failed": w.failed_since(from).map(|f| f.1), "reload_to_uncover_ms": back.map(|b| b - t1)}),
        );
    }
    report("i1", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn windows_open_only_for_a_visible_uncovered_target() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    // A window with no owner (no input reached any target: axio-control/1 has no input for
    // the remote layer yet) is refused; one in the target's own window is the target's.
    let unowned = w.op_value(tab, json!({"op": "test_window", "how": "front"}));
    let shown = w.op_value(tab, json!({"op": "test_window", "how": "child"}));
    // A tab that is hidden.
    let hidden = w.shell.open_tab(w.slot.clone(), &url("b", "/color?c=00ff00"), NavCause::User, false).unwrap();
    w.until(10.0, "hidden tab commits", |w| (w.shell.tab(hidden).unwrap().nav.host_generation() >= 1).then_some(()));
    let refused_hidden = w.op_value(hidden, json!({"op": "test_window", "how": "child"}));
    // Under the commit cover of a page that shows nothing for 3 s.
    let from = w.events.len();
    w.shell.navigate(tab, &url("c", "/stream?s=3"), NavCause::User).unwrap();
    w.until(10.0, "stream commit", |w| w.committed_since(tab, from));
    w.run_for(100);
    let covered = w.shell.tab(tab).unwrap().cover.covered();
    let refused_covered = w.op_value(tab, json!({"op": "test_window", "how": "child"}));
    let unhooked = w.op_value(tab, json!({"op": "test_window", "how": "unhooked"}));
    w.run_for(1500);
    let state = w.op_value(tab, json!({"op": "window_state"}));
    report(
        "windows",
        json!({"unowned": unowned, "visible_uncovered": shown, "hidden": refused_hidden, "covered": covered, "under_cover": refused_covered, "unhooked_under_cover": unhooked, "state": state}),
    );
    assert_eq!(shown["visible"], json!(true), "{shown}");
    assert_eq!(refused_hidden["visible"], json!(false), "{refused_hidden}");
    assert!(covered);
    assert_eq!(refused_covered["visible"], json!(false), "{refused_covered}");
}

// ---- the lifecycle rule (contract §21.9) ----
//
// The shell freezes a hidden tab after its 2 s grace when nothing holds it; this host freezes
// with WebKit's page suspension or refuses with its awake reasons. The review of M2.3
// (docs/native/findings/m2-hidden-tabs-review.md) found a request in flight killed, a page that
// decides itself whether it is frozen, private names that fail open, and a test hook that ends
// the helper; its probes are the tests below, with what the fix round added.

/// The host's state for this tab (test hook; never wakes the page).
fn hidden_state(w: &mut Wk, tab: TabId) -> Value {
    w.op_value(tab, json!({"op": "hold_state"}))
}

/// The shell's view of the tab's lifecycle.
fn life(w: &Wk, tab: TabId) -> Value {
    let t = w.shell.tab(tab).unwrap();
    json!({"state": format!("{:?}", t.life.state), "awake": t.life.awake.iter().map(|a| a.name()).collect::<Vec<_>>(),
           "freezable": t.life.freezable, "refused": format!("{:?}", t.life.refused), "agent_hold": t.life.agent_hold})
}

/// The test server's counters for WebSockets and slow downloads.
fn server_life() -> Value {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", server())).unwrap();
    write!(s, "GET /__life HTTP/1.1\r\nHost: a.localhost\r\nConnection: close\r\n\r\n").unwrap();
    let mut text = String::new();
    s.read_to_string(&mut text).unwrap();
    serde_json::from_str(text.split("\r\n\r\n").nth(1).unwrap_or("null")).unwrap_or(Value::Null)
}

fn log_tail(w: &Wk, n: usize) -> Vec<String> {
    let log = fs::read_to_string(&w.log).unwrap_or_default();
    let mut tail: Vec<String> = log.lines().rev().take(n).map(|l| l.chars().take(300).collect()).collect();
    tail.reverse();
    tail
}

/// A hidden tab the shell freezes (after the 2 s grace) is suspended by WebKit, its timers
/// stop, and it is resumed in place before it is shown: the same document and generation,
/// no commit, its timer running again.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_quiet_hidden_tab_is_frozen_by_the_shell_and_comes_back_in_place() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let armed =
        w.op_value(tab, json!({"op": "eval", "js": "window.__t=[];setInterval(()=>__t.push(Date.now()),100);true"}));
    assert_eq!(armed, json!(true));
    w.run_for(500);
    let before = hidden_state(&mut w, tab);
    let other = w.open(&url("b", "/color?c=00ff00"));
    let from = w.events.len();
    let hidden_at = now_ms();
    w.run_for(4000);
    let hidden = hidden_state(&mut w, tab);
    let shell_hidden = life(&w, tab);
    w.c.select(&mut w.shell, tab);
    let shown = w.try_until(5.0, |w| (!w.shell.tab(tab).unwrap().cover.covered()).then_some(now_ms()));
    w.run_for(300);
    let after = hidden_state(&mut w, tab);
    let ticks = w.op_value(tab, json!({"op": "eval", "js": "__t"}));
    let ticks: Vec<f64> = ticks.as_array().cloned().unwrap_or_default().iter().filter_map(|v| v.as_f64()).collect();
    let gap = ticks.windows(2).map(|p| p[1] - p[0]).fold(0.0, f64::max);
    w.run_for(1000);
    let n_after = w.op_value(tab, json!({"op": "eval", "js": "__t.length"})).as_u64().unwrap_or(0);
    let commits = w.committed_since(tab, from);
    report(
        "lifecycle_freeze",
        json!({"before": before, "hidden": hidden, "shell_while_hidden": shell_hidden, "after": after, "shell_after": life(&w, tab),
               "hidden_ms": shown.map(|t| t - hidden_at), "largest_tick_gap_ms": gap, "ticks": ticks.len(), "ticks_after_1s": n_after,
               "commit_while_hidden_or_shown": commits, "other": other.0}),
    );
    assert_eq!(hidden["suspended"], json!(true), "{hidden}");
    assert_eq!(shell_hidden["state"], json!("Some(Frozen)"), "{shell_hidden}");
    assert!(hidden["suspends"].as_u64().unwrap_or(0) >= 1, "{hidden}");
    assert_eq!(after["suspended"], json!(false), "{after}");
    assert!(after["resumes"].as_u64().unwrap_or(0) >= 1, "{after}");
    assert_eq!(after["gen"], before["gen"], "the same document: {before} {after}");
    assert!(commits.is_none(), "no commit: {commits:?}");
    assert!(shown.is_some(), "shown uncovered");
    assert!(gap >= 1500.0, "the timer stopped while suspended (largest gap {gap} ms)");
    assert!(n_after as usize >= ticks.len() + 5, "the timer runs again ({} -> {n_after})", ticks.len());
}

/// Review finding 4: a request in flight (a 6 s response) with the tab hidden 5 s. Fails
/// at 4109443b4 (`TypeError: Load failed`): the tab now stays in the background while it waits.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_request_in_flight_survives_five_seconds_hidden() {
    let mut out = serde_json::Map::new();
    for (name, hidden_ms) in [("hidden_1s", 1000u64), ("hidden_5s", 5000)] {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        w.op_value(
            tab,
            json!({"op": "eval", "js": "window.__r='pending';window.__ev=[];\
                for (const k of ['pagehide','pageshow','freeze','resume','visibilitychange']) addEventListener(k,e=>__ev.push(k+(e.persisted?':persisted':'')),true);\
                fetch('/img?s=6').then(r=>{__r='ok '+r.status},e=>{__r='failed: '+e});true"}),
        );
        let other = w.open(&url("b", "/color?c=00ff00"));
        w.run_for(hidden_ms);
        let state = hidden_state(&mut w, tab);
        let shell = life(&w, tab);
        w.c.select(&mut w.shell, tab);
        w.run_for(7000u64.saturating_sub(hidden_ms) + 1500);
        let result = w.op_value(tab, json!({"op": "eval", "js": "__r"}));
        let events = w.op_value(tab, json!({"op": "eval", "js": "__ev"}));
        out.insert(
            name.into(),
            json!({"suspended_while_hidden": state["suspended"], "awake": state["awake"], "shell": shell, "fetch": result, "page_events": events, "other": other.0}),
        );
    }
    let out = Value::Object(out);
    report("lifecycle_request_in_flight", out.clone());
    assert!(out["hidden_1s"]["fetch"].as_str().unwrap_or("").starts_with("ok"), "control: {out}");
    assert!(
        out["hidden_5s"]["fetch"].as_str().unwrap_or("").starts_with("ok"),
        "the request died with the tab hidden: {out}"
    );
    assert_eq!(out["hidden_5s"]["suspended_while_hidden"], json!(false), "{out}");
}

/// Review finding 5: a page whose load never ends (one image that does not answer). The
/// shell holds a load for 10 s, then asks; this host refuses (its suspension would end the
/// load): the tab stays in the background, throttled by WebKit, never frozen and never
/// running as if shown. The page can keep itself throttled, nothing more.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_page_that_never_finishes_loading_stays_in_the_background() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/imgpage?c=ff0000&s=30"));
    w.op_value(tab, json!({"op": "eval", "js": "window.__t=[];setInterval(()=>__t.push(Date.now()),100);true"}));
    let _other = w.open(&url("b", "/color?c=00ff00"));
    w.run_for(14_000);
    let state = hidden_state(&mut w, tab);
    let shell = life(&w, tab);
    let ticks = w.op_value(tab, json!({"op": "eval", "js": "[__t.filter(x=>x>Date.now()-9000).length, __t.length]"}));
    report(
        "lifecycle_never_ending_load",
        json!({"hidden_s": 14, "state": state, "shell": shell, "ticks_last_9s_and_total": ticks}),
    );
    assert_eq!(state["suspended"], json!(false), "{state}");
    assert!(state["awake"].as_array().is_some_and(|a| a.contains(&json!("loading"))), "{state}");
    assert_eq!(state["refused"], json!("awake"), "the shell asked after its bound: {state} {shell}");
    assert_eq!(shell["state"], json!("Some(Background)"), "{shell}");
}

/// Review finding 5: a hidden page with an open permission question (nobody can answer it
/// while the tab is hidden; the host denies it after 60 s). The tab stays in the background.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_an_open_permission_question_keeps_the_tab_in_the_background() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/perm?kind=geolocation"));
    w.op_value(tab, json!({"op": "eval", "js": "window.__t=[];setInterval(()=>__t.push(Date.now()),100);ask();true"}));
    w.run_for(300);
    let _other = w.open(&url("b", "/color?c=00ff00"));
    w.run_for(12_000);
    let state = hidden_state(&mut w, tab);
    let shell = life(&w, tab);
    report("lifecycle_permission_question", json!({"hidden_s": 12, "state": state, "shell": shell}));
    assert_eq!(state["suspended"], json!(false), "{state}");
    assert!(state["awake"].as_array().is_some_and(|a| a.contains(&json!("question"))), "{state}");
}

/// An agent navigates a frozen hidden tab: the page runs (the agent holds it) until the agent
/// lets go; then the shell freezes it again. Shown afterwards, nothing of the old document is
/// uncovered (review's `review_navigate_on_a_suspended_tab_then_show`, with the agent hold).
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_an_agent_navigates_a_frozen_tab_and_holds_it() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let _other = w.open(&url("b", "/color?c=0000ff"));
    w.run_for(3500);
    let frozen = hidden_state(&mut w, tab);
    let from = w.events.len();
    w.shell.navigate(tab, &url("a", "/color?c=00ff00"), NavCause::Agent).unwrap();
    let committed = w.try_until(10.0, |w| w.committed_since(tab, from));
    w.op_value(tab, json!({"op": "eval", "js": "window.__t=[];setInterval(()=>__t.push(Date.now()),100);true"}));
    w.run_for(6000);
    let held = hidden_state(&mut w, tab);
    let shell_held = life(&w, tab);
    w.shell.set_agent_hold(tab, false);
    w.run_for(3500);
    let released = hidden_state(&mut w, tab);
    let frames_from = w.frames.len();
    let from_show = w.events.len();
    w.c.select(&mut w.shell, tab);
    let uncovered = w.try_until(8.0, |w| {
        w.uncovered_since(tab, from_show).or((!w.shell.tab(tab).unwrap().cover.covered()).then_some(0.0))
    });
    w.run_for(1000);
    let ticks = w.op_value(tab, json!({"op": "eval", "js": "__t.length"})).as_u64().unwrap_or(0);
    let shown: Vec<&Frame> = w.frames[frames_from..].iter().filter(|f| f.selected == Some(tab) && !f.covered).collect();
    let old = shown.iter().filter(|f| near(rgb(f.center), hex("ff0000"))).count();
    let wrong_address = shown.iter().filter(|f| !f.address.contains("c=00ff00")).count();
    report(
        "lifecycle_agent_navigates",
        json!({"frozen_before": frozen["suspended"], "committed": committed.map(|c| c.1), "held": held, "shell_held": shell_held,
               "released": released, "uncovered": uncovered.is_some(), "old_document_frames": old, "wrong_address": wrong_address, "ticks": ticks}),
    );
    assert_eq!(frozen["suspended"], json!(true));
    assert!(committed.is_some(), "navigate on a frozen tab commits");
    assert_eq!(held["suspended"], json!(false), "the agent holds it: {held}");
    assert_eq!(shell_held["agent_hold"], json!(true));
    assert_eq!(released["suspended"], json!(true), "frozen again once released: {released}");
    assert!(uncovered.is_some(), "shown uncovered");
    assert_eq!(old, 0, "old document shown under the new address");
    assert_eq!(wrong_address, 0);
    // Held means running in the background: WebKit throttles a hidden page's timers (about one
    // tick a second here), it does not stop them.
    assert!(ticks >= 15, "the page ran while the agent held it ({ticks} ticks)");
}

/// The content process of a frozen tab is lost (a crash, the system reclaiming memory); the
/// tab is selected and reloaded. WebKit keeps such a page suspended for good and raises on a
/// load: the helper must answer `content_lost`, not end (I1), and the other tab keeps working.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_content_process_lost_while_frozen_does_not_end_the_helper() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let helper = w.host_pid(tab);
    let p = w.op(tab, json!({"op": "processes"}));
    let content: Vec<i32> = p["processes"]["content"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|c| c["pid"].as_i64().unwrap_or(0) as i32)
        .filter(|p| *p > 0 && *p != helper)
        .collect();
    assert_eq!(content.len(), 1, "one content process: {p}");
    let (other, _) = w.open_shown(&url("b", "/color?c=0000ff"));
    w.run_for(3500);
    let before = hidden_state(&mut w, tab);
    let from = w.events.len();
    // SAFETY: a signal to a process this test's own helper started.
    unsafe { libc::kill(content[0], libc::SIGKILL) };
    w.run_for(1500);
    w.c.select(&mut w.shell, tab);
    w.run_for(1500);
    let reload = w.shell.reload(tab, NavCause::User);
    w.run_for(3000);
    let alive_after = alive(helper);
    let state = if alive_after { hidden_state(&mut w, tab) } else { Value::Null };
    w.c.select(&mut w.shell, other);
    let other_ok = alive_after && w.op_value(other, json!({"op": "eval", "js": "1+1"})) == json!(2);
    report(
        "lifecycle_content_lost",
        json!({"suspended_before_loss": before["suspended"], "reload": format!("{reload:?}"), "helper_alive": alive_after,
               "host_failed": w.failed_since(from).map(|f| f.1), "state": state, "other_tab_runs": other_ok,
               "panel": w.shell.tab(tab).map(|t| format!("{:?}", t.panel)), "log": log_tail(&w, 8)}),
    );
    assert_eq!(before["suspended"], json!(true));
    assert!(alive_after, "the helper died");
    assert_eq!(state["content_lost"], json!(true), "{state}");
    assert!(other_ok, "the other tab still runs");
}

/// Review finding 6 (nit): the `kill_content` hook on a frozen tab ended the helper (WebKit
/// raises in `_killWebContentProcess` for a suspended page). It wakes the page first now.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_kill_content_on_a_frozen_tab() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let helper = w.host_pid(tab);
    let _other = w.open(&url("b", "/color?c=0000ff"));
    w.run_for(3500);
    let before = hidden_state(&mut w, tab);
    let answer = w.op(tab, json!({"op": "kill_content"}));
    w.run_for(2000);
    report("lifecycle_kill_content", json!({"before": before, "answer": answer, "helper_alive": alive(helper)}));
    assert_eq!(before["suspended"], json!(true));
    assert!(alive(helper), "the helper died: {answer}");
}

/// Review finding 6: without any of the private names the freeze needs, the helper starts,
/// says so, and never freezes (`freezable: false`).
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_without_a_private_name_no_tab_is_frozen() {
    let mut out = serde_json::Map::new();
    for name in [
        "_suspendPage:",
        "_resumePage:",
        "_isPlayingAudio",
        "_displayCaptureState",
        "_setResourceLoadDelegate:",
        "_WKResourceLoadInfo",
    ] {
        let mut opts = Opts::test();
        opts.extra = vec!["--hide-symbol".into(), name.into()];
        let mut w = Wk::new(opts);
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let _other = w.open(&url("b", "/color?c=0000ff"));
        w.run_for(4000);
        let state = hidden_state(&mut w, tab);
        let said =
            fs::read_to_string(&w.log).unwrap_or_default().lines().any(|l| l.contains("lifecycle: background only"));
        out.insert(
            name.into(),
            json!({"suspended": state["suspended"], "shell": life(&w, tab), "said_at_start": said}),
        );
    }
    let out = Value::Object(out);
    report("lifecycle_private_names", out.clone());
    for (name, v) in out.as_object().unwrap() {
        assert_eq!(v["suspended"], json!(false), "{name}: {out}");
        assert_eq!(v["shell"]["freezable"], json!(false), "{name}: {out}");
        assert_eq!(v["said_at_start"], json!(true), "{name}: {out}");
    }
}

/// A page with an open WebSocket hidden for 30 s: never frozen (WebKit's suspension closes
/// sockets), the socket stays open and carries messages both ways.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_websocket_survives_thirty_seconds_hidden() {
    let mut w = Wk::new(Opts::test());
    let before = server_life();
    let (tab, _) = w.open_shown(&url("a", "/life?what=ws"));
    w.until(10.0, "socket open", |w| (w.shell.tab(tab).unwrap().title == "open").then_some(()));
    let _other = w.open(&url("b", "/color?c=0000ff"));
    w.run_for(5000);
    let mid = server_life();
    w.run_for(25_000);
    let state = hidden_state(&mut w, tab);
    let after = server_life();
    let shell = life(&w, tab);
    w.c.select(&mut w.shell, tab);
    w.run_for(500);
    let page = w.op_value(tab, json!({"op": "eval", "js": "__ws"}));
    let sent_hidden = after["ws"]["got"].as_i64().unwrap_or(0) - mid["ws"]["got"].as_i64().unwrap_or(0);
    report(
        "lifecycle_websocket",
        json!({"state": state, "shell": shell, "server_before": before, "server_after": after, "page": page, "page_sent_25s_hidden": sent_hidden}),
    );
    assert_eq!(state["suspended"], json!(false), "{state}");
    assert!(state["awake"].as_array().is_some_and(|a| a.contains(&json!("connection"))), "{state}");
    assert_eq!(after["ws"]["closed"], before["ws"]["closed"], "a socket closed: {after}");
    assert_eq!(page["state"], json!(1), "{page}");
    assert!(page["got"].as_i64().unwrap_or(0) >= 25, "{page}");
    assert!(sent_hidden >= 5, "the hidden page still sends ({sent_hidden})");
}

/// A page with a WebRTC loopback (two peer connections, a data channel) hidden for 30 s:
/// never frozen, still connected after.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_webrtc_connection_survives_thirty_seconds_hidden() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/life?what=rtc"));
    let connected = w.try_until(15.0, |w| (w.shell.tab(tab).unwrap().title == "connected").then_some(()));
    let _other = w.open(&url("b", "/color?c=0000ff"));
    w.run_for(30_000);
    let state = hidden_state(&mut w, tab);
    let shell = life(&w, tab);
    w.c.select(&mut w.shell, tab);
    w.run_for(1500);
    let page = w.op_value(tab, json!({"op": "eval", "js": "__rtcState()"}));
    report(
        "lifecycle_webrtc",
        json!({"connected_before": connected.is_some(), "state": state, "shell": shell, "page": page}),
    );
    assert!(connected.is_some(), "the loopback never connected");
    assert_eq!(state["suspended"], json!(false), "{state}");
    assert_eq!(page["state"], json!("connected"), "{page}");
    assert_eq!(page["dc"], json!("open"), "{page}");
    // The page's 1 s sender is a timer of a hidden page: throttled by WebKit, never stopped.
    assert!(page["got"].as_i64().unwrap_or(0) >= 10, "{page}");
}

/// A download that takes 20 s, started and allowed in a shown tab that is then hidden: it
/// finishes, and the tab is not frozen while it runs.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_download_continues_while_its_tab_is_hidden() {
    let mut w = Wk::new(Opts::test());
    let before = server_life();
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let from = w.events.len();
    w.send_op(tab, json!({"op": "eval", "js": "const a=document.createElement('a');a.href='/slowdl?s=20';a.download='slow.bin';document.body.appendChild(a);a.click();1"}));
    let asked = w.try_until(10.0, |w| {
        w.events[from..].iter().find_map(|(_, e)| match e {
            ShellEvent::Prompt { tab: x, kind, .. } if *x == tab && format!("{kind:?}") == "Download" => Some(*kind),
            _ => None,
        })
    });
    let kind = asked.expect("download asked");
    w.shell.answer(tab, kind, true);
    w.run_for(1000);
    let _other = w.open(&url("b", "/color?c=0000ff"));
    w.run_for(5000);
    let state = hidden_state(&mut w, tab);
    let shell = life(&w, tab);
    let done = w.try_until(30.0, |_| {
        (server_life()["dl"]["finished"].as_i64() > before["dl"]["finished"].as_i64()).then_some(())
    });
    let after = server_life();
    report(
        "lifecycle_download",
        json!({"state": state, "shell": shell, "server_before": before, "server_after": after, "finished": done.is_some()}),
    );
    assert!(done.is_some(), "the download did not finish: {after}");
    assert_eq!(state["suspended"], json!(false), "{state}");
}

/// A tab that plays sound is never frozen, and the sound goes on while it is hidden.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_tab_that_plays_sound_keeps_playing_hidden() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/life?what=audio"));
    // evaluateJavaScript runs as a user gesture: playback may start.
    let started = w.op_value(tab, json!({"op": "eval", "js": "__a.play().then(()=>'playing',e=>'refused: '+e)"}));
    w.run_for(1500);
    let t0 = w.op_value(tab, json!({"op": "eval", "js": "__a.currentTime"})).as_f64().unwrap_or(0.0);
    let _other = w.open(&url("b", "/color?c=0000ff"));
    w.run_for(8000);
    let state = hidden_state(&mut w, tab);
    let shell = life(&w, tab);
    w.c.select(&mut w.shell, tab);
    w.run_for(500);
    let t1 = w.op_value(tab, json!({"op": "eval", "js": "[__a.currentTime, __a.paused]"}));
    let advanced = t1[0].as_f64().unwrap_or(0.0) - t0;
    report(
        "lifecycle_audio",
        json!({"started": started, "state": state, "shell": shell, "position_before_hidden": t0, "after": t1, "advanced_s": advanced}),
    );
    assert_eq!(state["suspended"], json!(false), "{state}");
    assert!(state["awake"].as_array().is_some_and(|a| a.contains(&json!("audio"))), "{state}");
    assert!(advanced > 7.0, "the sound stopped while hidden ({advanced} s)");
    assert_eq!(t1[1], json!(false));
}

// ---- The re-check of fix round 1 (`docs/native/findings/m2-hidden-tabs-recheck.md`): its
// probes, as tests. Finding 5 (a load that is neither fetch nor XHR) and finding 8 (a page
// can forge the tracker's flag: background, no more); the other two held already.
/// A response read through its stream (`(await fetch(u)).body.getReader()`), as a page that
/// shows a long answer while it arrives does. The tracker counts a fetch until one of
/// `text()`, `json()`... ends or the Response object is collected; the reader is not the
/// Response. PASS: the 24 s stream completes with the tab hidden for 20 s of it.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_streamed_response_survives_twenty_seconds_hidden() {
    let mut out = serde_json::Map::new();
    for (name, hide, junk) in [("shown", false, true), ("hidden", true, true), ("hidden_no_allocation", true, false)] {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let js = format!(
            "window.__r='pending';window.__n=0;window.__ev=[];\
             for (const k of ['pagehide','pageshow']) addEventListener(k,e=>__ev.push(k+(e.persisted?':persisted':'')+'@'+__n),true);\
             (async()=>{{ const reader=(await fetch('/slowdl?s=24')).body.getReader();\
               for(;;){{ const x=await reader.read(); if(x.done) break; __n+=x.value.length; if({junk}) for(let i=0;i<300;i++) window.__j=new Array(1000).fill(i); }}\
               __r='done '+__n; }})().catch(e=>{{__r='failed: '+e+' after '+__n}});true"
        );
        w.op_value(tab, json!({"op": "eval", "js": js}));
        if hide {
            let _other = w.open(&url("b", "/color?c=00ff00"));
        }
        w.run_for(6000);
        let at6 = hidden_state(&mut w, tab);
        w.run_for(14_000);
        let at20 = hidden_state(&mut w, tab);
        let shell = life(&w, tab);
        if hide {
            w.c.select(&mut w.shell, tab);
        }
        w.run_for(9000);
        let result = w.op_value(tab, json!({"op": "eval", "js": "__r"}));
        let events = w.op_value(tab, json!({"op": "eval", "js": "__ev"}));
        out.insert(
            name.into(),
            json!({"at_6s": {"suspended": at6["suspended"], "awake": at6["awake"]}, "at_20s": {"suspended": at20["suspended"], "awake": at20["awake"], "suspends": at20["suspends"]},
                   "shell_at_20s": shell, "stream": result, "page_events": events}),
        );
    }
    let out = Value::Object(out);
    report("lifecycle_streamed_response", out.clone());
    assert_eq!(out["shown"]["stream"], json!("done 20480"), "control: {out}");
    assert_eq!(out["hidden"]["stream"], json!("done 20480"), "the stream died with the tab hidden: {out}");
    assert_eq!(out["hidden_no_allocation"]["stream"], json!("done 20480"), "{out}");
}

/// A WebSocket made with the constructor of an empty frame (`iframe.contentWindow.WebSocket`,
/// the old way to get an unpatched constructor; also any script that runs in a frame the
/// user script does not reach). PASS: not suspended, the socket stays open.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_socket_made_in_an_empty_frame_keeps_the_tab_in_the_background() {
    let mut w = Wk::new(Opts::test());
    let before = server_life();
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    w.op_value(
        tab,
        json!({"op": "eval", "js": "const f=document.createElement('iframe');document.body.appendChild(f);const W=f.contentWindow.WebSocket;\
            window.__ws={got:0,state:-1,closed:null,frame_has_handler:!!(f.contentWindow.webkit&&f.contentWindow.webkit.messageHandlers&&f.contentWindow.webkit.messageHandlers.axioLife),\
              frame_ctor_wrapped:W!==W.prototype.constructor};\
            const ws=new W('ws://'+location.host+'/ws');ws.onopen=()=>{document.title='open'};ws.onmessage=()=>{__ws.got++};ws.onclose=e=>{__ws.closed=e.code};\
            setInterval(()=>{__ws.state=ws.readyState;if(ws.readyState===1)ws.send('ping')},1000);true"}),
    );
    w.until(10.0, "socket open", |w| (w.shell.tab(tab).unwrap().title == "open").then_some(()));
    let _other = w.open(&url("b", "/color?c=0000ff"));
    w.run_for(10_000);
    let state = hidden_state(&mut w, tab);
    let shell = life(&w, tab);
    let after = server_life();
    w.c.select(&mut w.shell, tab);
    w.run_for(1500);
    let page = w.op_value(tab, json!({"op": "eval", "js": "__ws"}));
    report(
        "lifecycle_frame_socket",
        json!({"state": {"suspended": state["suspended"], "awake": state["awake"]}, "shell": shell, "server_before": before, "server_after": after, "page": page}),
    );
    assert_eq!(state["suspended"], json!(false), "{state} {page}");
    assert_eq!(page["closed"], Value::Null, "{page}");
}

/// An image and a script that start loading after the page's load event (a feed's lazy image,
/// an app's lazy chunk), the tab hidden 5 s of their 7 s. PASS: the image arrives. (The script
/// row says nothing: the fixture answers with a PNG, so it errors in the control too.)
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_an_image_in_flight_survives_five_seconds_hidden() {
    let mut out = serde_json::Map::new();
    for (name, hidden_ms) in [("hidden_1s", 1000u64), ("hidden_5s", 5000)] {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        w.run_for(500);
        w.op_value(tab, json!({"op": "eval", "js": "window.__img='pending';const i=new Image();i.onload=()=>{__img='loaded'};i.onerror=()=>{__img='error'};i.src='/img?s=7';document.body.appendChild(i);window.__script='pending';const s=document.createElement('script');s.onload=()=>{__script='answered'};s.onerror=()=>{__script='error'};s.src='/img?s=7&x=1';document.head.appendChild(s);true"}));
        let _other = w.open(&url("b", "/color?c=00ff00"));
        w.run_for(hidden_ms);
        let state = hidden_state(&mut w, tab);
        w.c.select(&mut w.shell, tab);
        w.run_for(8000u64.saturating_sub(hidden_ms) + 2000);
        let result = w.op_value(tab, json!({"op": "eval", "js": "__img"}));
        let script = w.op_value(tab, json!({"op": "eval", "js": "__script"}));
        w.run_for(10_000);
        let later = w.op_value(tab, json!({"op": "eval", "js": "__img+' '+__script"}));
        out.insert(name.into(), json!({"suspended_while_hidden": state["suspended"], "awake": state["awake"], "image": result, "script": script, "ten_seconds_later": later}));
    }
    let out = Value::Object(out);
    report("lifecycle_image_in_flight", out.clone());
    assert_eq!(out["hidden_1s"]["image"], json!("loaded"), "control: {out}");
    assert_eq!(out["hidden_5s"]["image"], json!("loaded"), "{out}");
    assert_eq!(out["hidden_5s"]["suspended_while_hidden"], json!(false), "{out}");
    assert!(out["hidden_5s"]["awake"].as_array().is_some_and(|a| a.contains(&json!("request"))), "{out}");
}

const SEEN: &str = "(()=>{const s=(f)=>{try{return Function.prototype.toString.call(f).replace(/\\s+/g,' ').slice(0,70)}catch(e){return 'throws'}};\
  const mh=window.webkit&&webkit.messageHandlers;\
  return {handler:typeof(mh&&mh.axioLife), post:mh&&mh.axioLife?s(mh.axioLife.postMessage):null,\
    WebSocket:s(WebSocket), ws_is_its_prototypes_constructor:WebSocket===WebSocket.prototype.constructor,\
    EventSource_same:EventSource===EventSource.prototype.constructor, Worker_same:Worker===Worker.prototype.constructor,\
    RTCPeerConnection_same:RTCPeerConnection===RTCPeerConnection.prototype.constructor,\
    fetch:s(fetch), fetch_length:Function.prototype.toString.call(fetch).length, xhr_send:s(XMLHttpRequest.prototype.send),\
    response_text:s(Response.prototype.text), worker_terminate:s(Worker.prototype.terminate), rtc_close:s(RTCPeerConnection.prototype.close),\
    stack:(()=>{try{new XMLHttpRequest().send()}catch(e){return String(e.stack).replace(/\\s+/g,' ').slice(0,160)}return 'no throw'})()};})()";

/// What a page sees of the tracker, in two profiles, and what a page can do with the handler.
/// Measurement; the asserts are the claims the author makes (the same in every profile; a
/// forged flag keeps the tab in the background, no more).
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_what_a_page_sees_of_the_tracker_and_a_forged_flag() {
    let mut seen = vec![];
    for _ in 0..2 {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        seen.push(w.op_value(tab, json!({"op": "eval", "js": SEEN})));
    }
    // A page says it has a connection (a forged message to the handler), and runs a task loop.
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    w.op_value(
        tab,
        json!({"op": "eval", "js": format!("window.__n=0;window.__secs=[];window.__t0=Date.now();window.__ticks=0;let cur=0,curN=0;\
            const mc=new MessageChannel();mc.port1.onmessage=()=>{{__n++;const s=Math.floor((Date.now()-__t0)/1000);if(s!==cur){{__secs.push(__n-curN);cur=s;curN=__n}}mc.port2.postMessage(0)}};mc.port2.postMessage(0);\
            setInterval(()=>{{__ticks++}},100);\
            const f=document.createElement('iframe');f.src='{}';document.body.appendChild(f);true", url("b", "/color?c=00ff00"))}),
    );
    w.run_for(3000);
    w.op_value(tab, json!({"op": "eval", "js": "window.__forge=()=>webkit.messageHandlers.axioLife.postMessage({id:'forged',a:[1,0,0]});__forge();__shownSecs=__secs.slice();__shownTicks=__ticks;true"}));
    let _other = w.open(&url("c", "/color?c=0000ff"));
    w.run_for(24_000);
    let state = hidden_state(&mut w, tab);
    let shell = life(&w, tab);
    w.c.select(&mut w.shell, tab);
    w.run_for(500);
    let page = w.op_value(tab, json!({"op": "eval", "js": "({shown_loop_per_s:__shownSecs.slice(-2), hidden_loop_per_s:__secs.slice(__shownSecs.length+2,-1), ticks_hidden:__ticks-__shownTicks})"}));
    report(
        "lifecycle_tracker_seen",
        json!({"profile_1": seen[0], "profile_2": seen[1], "same_in_both_profiles": seen[0] == seen[1],
               "forged": {"state": {"suspended": state["suspended"], "awake": state["awake"], "refused": state["refused"]}, "shell": shell, "page": page}}),
    );
    assert_eq!(seen[0], seen[1], "the page-visible surface differs between profiles");
    assert_eq!(state["suspended"], json!(false), "{state}");
    // ...and no more than background (contract §21.9 item 4): the shell sees it hidden.
    assert_eq!(shell["state"], json!("Some(Background)"), "{shell}");
}

// ---- The re-check 2 of fix round 2 (`docs/native/findings/m2-hidden-tabs-recheck2.md`): its
// probes, as tests (findings 5 and 6 for WebKit; finding 3's cross-tab case, which WebKit's
// suspension passes).
/// Loads that are over (answered, aborted, redirected, failed, their frame removed) must not
/// hold the tab: every one the resource-load delegate counted has to be uncounted. PASS: each
/// page is suspended 6 s after hiding, with nothing awake. One exception, measured: an image
/// whose `src` the page cleared is not cancelled by WebKit (its load goes on and completes when
/// the server answers, seen in the delegate), so it is live and holds, as `request`.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_loads_that_ended_do_not_hold_the_tab() {
    let cases = [
        ("control_nothing", "true"),
        ("beacon", "navigator.sendBeacon('/echo','x')"),
        ("fetch_keepalive", "fetch('/slow?s=1',{keepalive:true}).catch(()=>{});true"),
        ("fetch_aborted", "const c=new AbortController();fetch('/img?s=25',{signal:c.signal}).catch(()=>{});setTimeout(()=>c.abort(),300);true"),
        ("image_src_cleared", "const i=new Image();i.src='/img?s=25';document.body.appendChild(i);setTimeout(()=>{i.src='';i.remove()},300);true"),
        ("frame_removed", "const f=document.createElement('iframe');f.src='/slow?s=9';document.body.appendChild(f);setTimeout(()=>f.remove(),300);true"),
        ("xhr_aborted", "const x=new XMLHttpRequest();x.open('GET','/img?s=25');x.send();setTimeout(()=>x.abort(),300);true"),
        ("redirect", "fetch('/redirect?to=/echo').then(r=>r.text()).catch(()=>{});true"),
        ("failed_connect", "fetch('http://127.0.0.1:9/x',{mode:'no-cors'}).catch(()=>{});true"),
        ("socket_closed", "const s=new WebSocket('ws://'+location.host+'/ws');s.onopen=()=>s.close();true"),
        ("worker_ended", "const w=new Worker(URL.createObjectURL(new Blob(['postMessage(1)'])));w.onmessage=()=>w.terminate();true"),
        ("fifty_images_done", "for(let i=0;i<50;i++){const m=new Image();m.src='/img?s=0&n='+i;document.body.appendChild(m)}true"),
    ];
    let mut out = serde_json::Map::new();
    let mut held = vec![];
    for (name, js) in cases {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        w.run_for(300);
        w.op_value(tab, json!({"op": "eval", "js": js}));
        w.run_for(2500);
        let shown = hidden_state(&mut w, tab);
        let _other = w.open(&url("b", "/color?c=00ff00"));
        w.run_for(6000);
        let state = hidden_state(&mut w, tab);
        let live = name == "image_src_cleared"; // WebKit's own load goes on (above)
        if live != (state["suspended"] != json!(true)) {
            held.push(name);
        }
        out.insert(
            name.into(),
            json!({"awake_while_shown_2_5s_after": shown["awake"], "suspended_6s_hidden": state["suspended"],
                                       "awake": state["awake"], "shell": life(&w, tab),
                                       "loads": state["loads"], "loads_frames": state["loads_frames"], "prunes": state["prunes"],
                                       "pruned": state["pruned"], "prune_timeouts": state["prune_timeouts"]}),
        );
    }
    let out = Value::Object(out);
    report("lifecycle_loads_that_ended", out.clone());
    assert!(held.is_empty(), "held (or, for the cleared image, not held): {held:?} {out}");
}

/// A load that does not end: an image the server answers after 30 s, and a page that asks
/// again each time its 9 s request is answered (a long poll). `request` has no bound on
/// WebKit (its suspension would end the load): both hold while they last, and the long poll's
/// gap is covered by the linger (recheck 2, findings 5 and 6).
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_long_load_and_a_long_poll_hold_the_tab() {
    let cases = [
        ("image_30s", "const i=new Image();i.src='/img?s=30';document.body.appendChild(i);true"),
        ("long_poll_9s_again", "const poll=()=>fetch('/slow?s=9').then(r=>r.text()).then(poll,poll);poll();true"),
    ];
    let mut out = serde_json::Map::new();
    for (name, js) in cases {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        w.op_value(tab, json!({"op": "eval", "js": js}));
        w.run_for(500);
        let _other = w.open(&url("b", "/color?c=00ff00"));
        let mut rows = vec![];
        for at in [6u64, 16, 26, 40] {
            let last = rows.last().map(|r: &Value| r["hidden_s"].as_u64().unwrap()).unwrap_or(0);
            w.run_for((at - last) * 1000);
            let state = hidden_state(&mut w, tab);
            rows.push(json!({"hidden_s": at, "suspended": state["suspended"], "awake": state["awake"],
                             "suspend_refused": state["suspend_refused"], "shell": life(&w, tab)["state"]}));
        }
        out.insert(name.into(), json!(rows));
    }
    let out = Value::Object(out);
    report("lifecycle_long_load_and_poll", out.clone());
    for row in out["long_poll_9s_again"].as_array().unwrap() {
        assert_eq!(row["suspended"], json!(false), "the long poll was cut off: {out}");
    }
    for row in &out["image_30s"].as_array().unwrap()[..3] {
        assert_eq!(row["suspended"], json!(false), "the image was cut off: {out}");
    }
}

/// An image that loads in a frame of another site (the delegate has to see frames too), the
/// tab hidden 5 s of its 7 s. PASS: not suspended, `request`.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_load_in_a_frame_of_another_site_holds_the_tab() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    w.op_value(
        tab,
        json!({"op": "eval", "js": format!("const f=document.createElement('iframe');f.src='{}';document.body.appendChild(f);true", url("b", "/imgpage?s=7"))}),
    );
    w.run_for(800);
    let _other = w.open(&url("c", "/color?c=0000ff"));
    w.run_for(5000);
    let state = hidden_state(&mut w, tab);
    w.run_for(6000);
    let later = hidden_state(&mut w, tab);
    report(
        "lifecycle_frame_image",
        json!({"hidden_5s": {"suspended": state["suspended"], "awake": state["awake"]},
               "hidden_11s_image_answered_at_7": {"suspended": later["suspended"], "awake": later["awake"]}}),
    );
    assert_eq!(state["suspended"], json!(false), "{state}");
    assert!(state["awake"].as_array().is_some_and(|a| a.contains(&json!("request"))), "{state}");
    assert_eq!(later["suspended"], json!(true), "frozen once the image arrived: {later}");
}

const HOLDER: &str = "window.__s={lock:'none',pings:0};\
  const open=indexedDB.open('shared',1);open.onupgradeneeded=()=>open.result.createObjectStore('s');\
  open.onsuccess=()=>{const db=open.result;db.onversionchange=()=>{db.close();__s.closed_for_upgrade=true};document.title='ready'};\
  const bc=new BroadcastChannel('c');bc.onmessage=(e)=>{if(e.data==='ping'){__s.pings++;bc.postMessage('pong')}};\
  document.addEventListener('visibilitychange',()=>{if(document.hidden&&navigator.locks)navigator.locks.request('save',async()=>{\
    __s.lock='held';await new Promise(r=>setTimeout(r,4000));__s.lock='released'})});true";
const ASKER: &str = "window.__out={locks:!!navigator.locks};const t0=performance.now();const ms=()=>Math.round(performance.now()-t0);\
  const bc=new BroadcastChannel('c');bc.onmessage=(e)=>{if(e.data==='pong'&&!('pong_ms' in __out))__out.pong_ms=ms()};bc.postMessage('ping');\
  if(navigator.locks)navigator.locks.request('save',async()=>{__out.lock_ms=ms()});\
  const open=indexedDB.open('shared',2);open.onblocked=()=>{__out.blocked_ms=ms()};open.onupgradeneeded=()=>{__out.upgrade_ms=ms()};\
  open.onsuccess=()=>{__out.open_ms=ms();open.result.close()};open.onerror=()=>{__out.error=String(open.error)};true";

/// A hidden tab has an IndexedDB connection open (it closes it on `versionchange`, as it
/// should), answers on a BroadcastChannel and takes a Web Lock for 4 s when hidden. A visible
/// tab of the same site upgrades the database, pings, and asks for the lock. Control: asked
/// right after hiding (the holder is not frozen yet). PASS: the visible tab gets the lock and
/// the upgraded database with the holder frozen as well (WebKit's suspension lets both go).
/// The frozen holder's BroadcastChannel answer comes when it runs again: that is what frozen
/// means, so it is recorded, not required.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn lifecycle_a_frozen_tab_and_a_visible_tab_of_the_same_site() {
    let mut out = serde_json::Map::new();
    for (name, wait_ms) in [("control_asked_at_once", 0u64), ("holder_frozen", 5000)] {
        let mut w = Wk::new(Opts::test());
        let (holder, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        w.op_value(holder, json!({"op": "eval", "js": HOLDER}));
        w.until(10.0, "holder ready", |w| (w.shell.tab(holder).unwrap().title == "ready").then_some(()));
        let (asker, _) = w.open_shown(&url("a", "/color?c=00ff00"));
        w.run_for(wait_ms);
        let before = hidden_state(&mut w, holder);
        w.op_value(asker, json!({"op": "eval", "js": ASKER}));
        w.run_for(9000);
        let got = w.op_value(asker, json!({"op": "eval", "js": "__out"}));
        let after = hidden_state(&mut w, holder);
        out.insert(
            name.into(),
            json!({"holder_when_asked": {"suspended": before["suspended"], "awake": before["awake"]}, "visible_tab_after_9s": got,
                   "holder_after": {"suspended": after["suspended"], "awake": after["awake"]}, "holder_shell": life(&w, holder)}),
        );
    }
    let out = Value::Object(out);
    report("lifecycle_cross_tab", out.clone());
    let c = &out["control_asked_at_once"]["visible_tab_after_9s"];
    let f = &out["holder_frozen"]["visible_tab_after_9s"];
    assert!(c["pong_ms"].is_number() && c["open_ms"].is_number(), "control: {out}");
    assert_eq!(out["holder_frozen"]["holder_when_asked"]["suspended"], json!(true), "the holder was frozen: {out}");
    assert!(f["open_ms"].is_number() && (f["locks"] == json!(false) || f["lock_ms"].is_number()), "{out}");
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn sandbox_the_kernel_verdict_and_what_the_helper_reaches() {
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    // A canary of this test only, in the home folder.
    let canary_dir = home.join("axio-native/m1-webkit-mac/canary");
    fs::create_dir_all(&canary_dir).unwrap();
    let canary = canary_dir.join("secret.txt");
    fs::write(&canary, "canary").unwrap();
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let write_ok = w.test_dir.join("w.txt");
    let probe = w.op_value(
        tab,
        json!({"op": "probe_files", "read": [canary.display().to_string(), "/etc/hosts"],
               "write": [write_ok.display().to_string(), canary_dir.join("planted.txt").display().to_string()],
               "fork": true, "mach": ["com.apple.pasteboard.1", "com.apple.coreservices.launchservicesd"]}),
    );
    report("sandbox_deny_list", json!({"probe": probe, "hello": w.hello_line()}));
    assert_eq!(probe["files"][canary.display().to_string()]["read_errno"], json!(1), "{probe}");
    assert_eq!(probe["files"][write_ok.display().to_string()]["write_errno"], json!(0), "{probe}");
    assert_ne!(probe["fork_errno"], json!(0), "{probe}");
    drop(w);
    let _ = fs::remove_dir_all(&canary_dir);
}

/// The strict profile the shell runs (M2.1 on): the first page and a second navigation load,
/// for the product host (what the shell starts) and the test host. It used to only record the
/// result, which hid that every load failed with NSURLErrorUnknown until the resolver's socket
/// was opened (attempt 4).
///
/// KNOWN GAP, recorded and not asserted (12 Dec 2026, pending the owner's decision): a page
/// still reaches a loopback port the helper's profile closes. The networking process makes the
/// connection, so the helper's `localhost` rule does not govern it; it never did (with the
/// resolver closed nothing loaded at all). See webkit-host/mac-remote/README.md.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn sandbox_strict_loads_pages() {
    let product = Opts {
        sandbox: Sandbox::Strict,
        build: "product",
        variant: Variant::Product,
        allow_test: false,
        ..Opts::test()
    };
    for (name, opts) in [("product", product), ("test", Opts { sandbox: Sandbox::Strict, ..Opts::test() })] {
        let mut w = Wk::new(opts);
        let (tab, open_ms) = w.open_shown(&url("a", "/color?c=ff0000"));
        let from = w.events.len();
        let t0 = now_ms();
        let second = url("b", "/color?c=00ff00");
        w.shell.navigate(tab, &second, NavCause::User).unwrap();
        let shown = w.until(20.0, "second page shown", |w| {
            (w.shell.tab(tab).unwrap().nav.url() == second).then(|| w.uncovered_since(tab, from)).flatten()
        });
        // Another loopback port with a listener on it (the known gap: it is reached).
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        let port = other.local_addr().unwrap().port();
        w.shell.navigate(tab, &format!("http://c.localhost:{port}/"), NavCause::User).unwrap();
        let refused = w.try_until(3.0, |w| w.shell.tab(tab).unwrap().nav.failure().is_some().then_some(()));
        w.run_for(500);
        let accepted = std::iter::from_fn(|| other.accept().ok()).count();
        report(
            "sandbox_strict",
            json!({"host": name, "open_to_uncover_ms": open_ms, "second_uncover_ms": shown - t0,
                   "other_port_failed": refused.is_some(), "other_port_connections": accepted,
                   "known_gap": "loopback is not closed for the networking process"}),
        );
        // The known gap above: recorded, not asserted.
        let _ = (accepted, refused);
    }
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn security_refusals() {
    let mut rows = BTreeMap::new();
    let mut attempt = |name: &str, opts: Opts, raw: Option<&str>| {
        let mut w = Wk::new(opts);
        let from = w.events.len();
        let tab = w.open(&url("a", "/color?c=ff0000"));
        if let Some(line) = raw {
            w.try_until(10.0, |w| w.uncovered_since(tab, from));
            w.send_op(tab, json!({"op": "raw", "line": line}));
        }
        let failed = w.try_until(12.0, |w| w.failed_since(from));
        rows.insert(name.to_owned(), json!({"failed": failed.map(|f| f.1)}));
    };
    // A test build behind a product pin, a shell that allows no test hosts.
    attempt("test_build_product_pin", Opts { variant: Variant::Product, allow_test: false, ..Opts::test() }, None);
    // A host that is not sandboxed, where the slot requires it.
    attempt("no_sandbox_required", Opts { sandbox: Sandbox::Off, ..Opts::test() }, None);
    // A private symbol missing: the host refuses to serve.
    attempt(
        "private_api_missing",
        Opts { extra: vec!["--hide-symbol".into(), "_doAfterNextPresentationUpdate:".into()], ..Opts::test() },
        None,
    );
    // A line with a field its event does not have.
    attempt("extra_field", Opts::test(), Some(r#"{"event":"heartbeat","n":99,"ht":1}"#));
    report("security", json!(rows));
    for (name, row) in &rows {
        assert!(row["failed"].is_string(), "{name}: the shell accepted it: {row}");
    }
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn product_build_serves_sandboxed_without_test_hooks() {
    let mut w = Wk::new(Opts { build: "product", variant: Variant::Product, allow_test: false, ..Opts::test() });
    let (tab, open_ms) = w.open_shown(&url("a", "/color?c=ff0000"));
    let g = url("b", "/color?c=00ff00");
    let from = w.events.len();
    let t0 = now_ms();
    w.shell.navigate(tab, &g, NavCause::User).unwrap();
    let t = w.until(10.0, "second page", |w| w.uncovered_since(tab, from));
    report(
        "product",
        json!({"open_to_uncover_ms": open_ms, "navigate_to_uncover_ms": t - t0, "hello": w.hello_line()}),
    );
}

#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn t3_back_from_zero_processes() {
    let rounds: usize = std::env::var("AXIO_WK_T3_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    let mut w = Wk::new(Opts::test());
    let mut rows = vec![];
    let (mut tab, cold) = w.open_shown(&url("a", "/color?c=ff0000"));
    for i in 0..rounds {
        let pids = w.processes(tab);
        let t_close = now_ms();
        w.shell.close_tab(tab);
        let asked = w.shell.stop_idle_hosts();
        let zero = w.try_until(30.0, |w| {
            (w.shell.supervisor().hosts().is_empty() && pids.iter().all(|p| !alive(*p))).then_some(now_ms())
        });
        let left: Vec<i32> = pids.iter().copied().filter(|p| alive(*p)).collect();
        let from = w.events.len();
        let t_open = now_ms();
        tab = w.open(&url("a", &format!("/color?c=ff0000&round={i}")));
        let back = w.until(20.0, "back from zero", |w| w.uncovered_since(tab, from));
        let ready = w.events[from..].iter().find_map(|(t, e)| matches!(e, ShellEvent::HostReady { .. }).then_some(*t));
        let commit = w.committed_since(tab, from).map(|c| c.0);
        let gen = w.shell.tab(tab).unwrap().nav.host_generation();
        let target = w.target(tab);
        let fp = w.first_paints().get(&gen).map(|f| f.1);
        let host_commit = w.host_times("commit").get(&(target, gen)).copied();
        rows.push(json!({"pids": pids.len(), "asked": asked, "to_zero_ms": zero.map(|z| z - t_close), "left": left, "back_ms": back - t_open,
                         "hello_ms": ready.map(|r| r - t_open), "host_commit_ms": host_commit.map(|c| c - t_open),
                         "shell_commit_ms": commit.map(|c| c - t_open), "first_paint_ms": fp.map(|f| f - t_open)}));
    }
    let mut back: Vec<f64> = rows.iter().map(|r| r["back_ms"].as_f64().unwrap()).collect();
    back.sort_by(f64::total_cmp);
    let mut zero: Vec<f64> = rows.iter().filter_map(|r| r["to_zero_ms"].as_f64()).collect();
    zero.sort_by(f64::total_cmp);
    report(
        "t3",
        json!({"cold_open_ms": cold, "rounds": rows, "back_ms": {"min": back.first(), "median": back.get(back.len() / 2), "max": back.last()},
               "to_zero_ms": {"min": zero.first(), "median": zero.get(zero.len() / 2), "max": zero.last(), "reached": zero.len()},
               "sandbox": "deny-list, kernel verdict required", "load": load_avg()}),
    );
}

// ---- The M1 security review (`docs/native/reviews/m1-webkit-mac-security.md`): its probes
// as regression tests. Pages: `/rv-*` in tests/server.py (the review's probe pages). Each
// failed at `aae773f74`; the numbers there are in the findings (M1, fix round 1).

fn review_rounds(default: usize) -> usize {
    std::env::var("AXIO_WK_RV_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

impl Wk {
    /// How many `axio-wk <kind> ...` lines the host logged.
    fn log_count(&self, kind: &str) -> usize {
        let prefix = format!("axio-wk {kind} ");
        fs::read_to_string(&self.log).unwrap_or_default().lines().filter(|l| l.starts_with(&prefix)).count()
    }

    /// What the shell holds for `tab`, as one line.
    fn state(&self, tab: TabId) -> String {
        match self.shell.tab(tab) {
            Some(t) => format!(
                "url={} gen={} covered={} panel={:?} pending={:?} failure={:?} bound={}",
                t.nav.url(),
                t.nav.host_generation(),
                t.cover.covered(),
                t.panel,
                t.nav.pending().map(|p| p.url.clone()),
                t.nav.failure().map(|f| f.kind),
                t.binding.is_some()
            ),
            None => "no tab".into(),
        }
    }

    /// The page asks for its location; prompts and refusals for it in the next `ms`.
    fn ask_location(&mut self, tab: TabId, ms: u64) -> Vec<Value> {
        let from = self.events.len();
        self.send_op(
            tab,
            json!({"op": "eval", "js": "navigator.geolocation.getCurrentPosition(function(){},function(){});1"}),
        );
        self.run_for(ms);
        self.events[from..]
            .iter()
            .filter_map(|(_, e)| match e {
                ShellEvent::Prompt { tab: x, kind, origin, .. } if *x == tab => {
                    Some(json!({"prompt": format!("{kind:?}"), "asked_under": origin}))
                }
                ShellEvent::Refused { tab: x, kind, .. } if *x == tab => Some(json!({"refused": format!("{kind:?}")})),
                _ => None,
            })
            .collect()
    }
}

fn origin_of(address: &str) -> String {
    native_shell::origin::parse(address).map(|a| a.origin).unwrap_or_default()
}

/// Finding 1 (I3, I5), the review's `rv_i3_a_busy_page_and_a_split_answer`. The page of
/// site a starts a load of its own (headers at once, document 250 ms later) and keeps its
/// content process busy from 100 ms to 1 s; the user navigates to site b in that time, and
/// b answers only after 4 s. The page's document commits after the shell's navigation:
/// it must be reported under its own address, and a prompt it raises asked under its own
/// origin. At `aae773f74`: the address of b over a document of a, uncovered, 16 of 16, and
/// every prompt asked under b.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn f1_a_page_commit_after_the_users_navigation_keeps_its_own_address() {
    let rounds = review_rounds(8);
    let mut w = Wk::new(Opts::test());
    let mut rows = vec![];
    for hang in [1u8, 2] {
        for i in 0..rounds {
            let (tab, _) = w.open_shown(&url("a", &format!("/rv-e1?c=ff0000&i={i}")));
            let typed = url("b", &format!("/rv-slow?d=4000&c=0000ff&i={i}"));
            let e2 = format!("/rv-e2?d=0&body=250&c=00ff00&hang={hang}&i={i}");
            let from = w.events.len();
            w.send_op(tab, json!({"op": "eval", "js": format!("arm({e2:?}, 100, 900)")}));
            w.run_for(500 + (i as u64 % 8) * 50);
            let t_nav = now_ms();
            w.shell.navigate(tab, &typed, NavCause::User).unwrap();
            // Until b answers (4 s), no address of b can be its document's.
            let (mut b_uncovered_ms, mut last) = (0.0, t_nav);
            while now_ms() < t_nav + 2000.0 {
                w.pump();
                let now = now_ms();
                if let Some(t) = w.shell.tab(tab) {
                    if t.nav.url().starts_with(&url("b", "")) && !t.cover.covered() {
                        b_uncovered_ms += now - last;
                    }
                }
                last = now;
            }
            assert!(w.failed_since(from).is_none(), "host failed: {}", w.diagnostics());
            let page = w.op_value(tab, json!({"op": "eval", "js": "location.href"})).as_str().unwrap_or("").to_owned();
            let shell = w.shell.tab(tab).map(|t| t.nav.url().to_owned()).unwrap_or_default();
            let fault = w.fault_since(tab, from).map(|f| f.1);
            let prompts = if fault.is_none() { w.ask_location(tab, 800) } else { vec![] };
            let wrong_prompts =
                prompts.iter().filter(|p| p["asked_under"].as_str().is_some_and(|o| o != origin_of(&page))).count();
            // b's document, 4 s after the navigation: does it come?
            let typed_loaded = w.try_until(4.0, |w| {
                w.shell.tab(tab).is_some_and(|t| t.nav.url() == typed && !t.cover.covered()).then_some(now_ms() - t_nav)
            });
            rows.push(json!({"hang": hang, "round": i, "shell_at_2s": shell, "page_at_2s": page, "tab_fault": fault,
                             "wrong_address": shell.starts_with(&url("b", "")) && page.starts_with(&url("a", "")),
                             "b_uncovered_ms_before_b_answered": b_uncovered_ms.round(), "prompts": prompts, "wrong_prompts": wrong_prompts,
                             "typed_loaded_ms": typed_loaded.map(f64::round), "then": w.state(tab)}));
            w.shell.close_tab(tab);
            w.run_for(80);
        }
    }
    let count = |key: &str| rows.iter().filter(|r| r[key] == json!(true)).count();
    let summary = json!({"runs": rows.len(), "wrong_address": count("wrong_address"),
                         "b_uncovered_early": rows.iter().filter(|r| r["b_uncovered_ms_before_b_answered"].as_f64() > Some(0.0)).count(),
                         "prompts_under_another_origin": rows.iter().map(|r| r["wrong_prompts"].as_u64().unwrap_or(0)).sum::<u64>(),
                         "tab_faults": rows.iter().filter(|r| !r["tab_fault"].is_null()).count(),
                         "typed_loaded": rows.iter().filter(|r| !r["typed_loaded_ms"].is_null()).count(),
                         "commit_url_differs_logged": w.log_count("commit_url_differs"), "page_nav_refused_logged": w.log_count("page_nav_refused"),
                         "load": load_avg()});
    report("f1_busy_page_split_answer", json!({"summary": summary, "rows": rows}));
    assert_eq!(summary["wrong_address"], json!(0), "{summary}");
    assert_eq!(summary["b_uncovered_early"], json!(0), "{summary}");
    assert_eq!(summary["prompts_under_another_origin"], json!(0), "{summary}");
    assert_eq!(summary["tab_faults"], json!(0), "{summary}");
}

/// Finding 2, the review's `rv_a_renaming_page_and_a_typed_navigation`: a page renames
/// itself (`history.replaceState`) every 0 or 50 ms while the user navigates away. The
/// rename stays inside the page's own origin, so the tab must not end. At `aae773f74`:
/// a tab fault (`origin_changed_without_commit`) 8 of 8 at both rates.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn f2_a_renaming_page_and_a_typed_navigation() {
    let rounds = review_rounds(8);
    let mut rows = vec![];
    for (name, page) in [
        ("rename_every_0_ms", "/rv-push?every=0&c=ff0000"),
        ("rename_every_50_ms", "/rv-push?every=50&c=ff0000"),
        ("no_rename", "/rv-slow?c=ff0000"),
    ] {
        let mut w = Wk::new(Opts::test());
        let mut outcomes = vec![];
        for i in 0..rounds {
            let (tab, _) = w.open_shown(&url("a", page));
            w.run_for(300);
            let from = w.events.len();
            let to = url("b", &format!("/rv-slow?d=300&c=0000ff&i={i}"));
            let t0 = now_ms();
            w.shell.navigate(tab, &to, NavCause::User).unwrap();
            let out = w.try_until(6.0, |w| {
                if let Some(f) = w.fault_since(tab, from) {
                    return Some((format!("tab_fault:{}", f.1), f.0));
                }
                if let Some(f) = w.failed_since(from) {
                    return Some((format!("host_failed:{}", f.1), f.0));
                }
                let t = w.shell.tab(tab)?;
                (t.nav.url() == to && w.uncovered_since(tab, from).is_some()).then(|| ("arrived".to_owned(), now_ms()))
            });
            let (what, at) = out.unwrap_or(("nothing_in_6_s".into(), now_ms()));
            outcomes.push(json!({"outcome": what, "ms": ((at - t0) * 10.0).round() / 10.0}));
            w.shell.close_tab(tab);
            w.run_for(80);
        }
        let arrived = outcomes.iter().filter(|o| o["outcome"] == json!("arrived")).count();
        rows.push(json!({"page": name, "navigations": outcomes.len(), "arrived": arrived, "outcomes": outcomes}));
    }
    report("f2_rename_and_typed_navigation", json!({"rows": rows, "load": load_avg()}));
    for row in &rows {
        assert_eq!(row["arrived"], row["navigations"], "{row}");
    }
}

/// Finding 3, the review's `rv_stop_idle_hosts_and_an_open_right_after`: the last tab
/// closes, `stop_idle_hosts`, and a tab opens at once. The open is accepted, waits for the
/// reap and loads in a new helper. At `aae773f74`: refused (`Err(Reaping)`) 4 of 4, accepted
/// only 31-37 ms later.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn f3_an_open_right_after_stop_idle_hosts() {
    let mut w = Wk::new(Opts::test());
    let (mut tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let mut rows = vec![];
    for i in 0..review_rounds(4) {
        let pid = w.host_pid(tab);
        w.shell.close_tab(tab);
        let asked = w.shell.stop_idle_hosts();
        let t0 = now_ms();
        let from = w.events.len();
        let page = url("a", &format!("/color?c=ff0000&again={i}"));
        let opened = w.shell.open_tab(w.slot.clone(), &page, NavCause::User, true);
        let first = format!("{:?}", opened.as_ref().map(|_| "ok"));
        let opened = opened.unwrap_or_else(|e| panic!("round {i}: the open was refused: {e:?}"));
        let waited = w.shell.waiting_for_host(opened).is_some();
        w.c.select(&mut w.shell, opened);
        let bound = w.try_until(10.0, |w| w.shell.tab(opened)?.binding.map(|_| now_ms()));
        let shown = w.try_until(20.0, |w| w.uncovered_since(opened, from));
        rows.push(json!({"asked": asked, "first_open": first, "waited_for_the_reap": waited,
                         "bound_after_ms": bound.map(|b| ((b - t0) * 10.0).round() / 10.0),
                         "uncovered_after_ms": shown.map(|s| ((s - t0) * 10.0).round() / 10.0),
                         "old_helper_alive_at_the_end": alive(pid), "new_helper": w.host_pid(opened) != pid}));
        assert!(shown.is_some(), "round {i}: {}", w.diagnostics());
        assert!(!alive(pid) && w.host_pid(opened) != pid, "round {i}: {rows:?}");
        tab = opened;
    }
    report("f3_stop_idle_then_open", json!({"rows": rows, "load": load_avg()}));
}

/// Finding 4, the review's `rv_i3_a_page_that_keeps_committing`: a page of site a commits
/// a new document of its own every 5, 20 or 100 ms, and on a navigation it did not start
/// (beforeunload) starts a load that never answers. The user's navigation to site b goes
/// first: the page's loads are refused until it commits or fails. At `aae773f74` b never
/// loaded in 80 of 80 runs (5 ms), 27 of 40 (20 ms), 37 of 40 (100 ms).
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn f4_a_typed_navigation_beats_a_page_that_keeps_navigating() {
    let rounds = review_rounds(12);
    let mut w = Wk::new(Opts::test());
    let mut summary = vec![];
    let mut all = vec![];
    for every in [5u64, 20, 100] {
        let refused_before = w.log_count("page_nav_refused");
        let mut rows = vec![];
        for i in 0..rounds {
            let (tab, _) = w.open_shown(&url("a", &format!("/rv-chain?c=ff0000&i={i}")));
            let typed = url("b", &format!("/rv-slow?d=1500&c=0000ff&e={every}&i={i}"));
            let from = w.events.len();
            w.send_op(tab, json!({"op": "eval", "js": format!("start({every})")}));
            w.run_for(300 + (i as u64 * 37) % 100);
            let commits_before = w.shell.tab(tab).map_or(0, |t| t.nav.generation());
            let t_nav = now_ms();
            w.shell.navigate(tab, &typed, NavCause::User).unwrap();
            // b answers after 1.5 s; the page tries to replace its load all that time.
            let arrived = w.try_until(8.0, |w| {
                let t = w.shell.tab(tab)?;
                (t.nav.url() == typed && !t.cover.covered()).then(|| now_ms() - t_nav)
            });
            let page = if arrived.is_some() {
                w.op_value(tab, json!({"op": "eval", "js": "location.href"})).as_str().unwrap_or("").to_owned()
            } else {
                String::new()
            };
            let row = json!({"every_ms": every, "round": i, "commits_before": commits_before, "typed_loaded_ms": arrived.map(f64::round),
                             "page_then": page, "page_is_b": page.starts_with(&url("b", "")), "tab_fault": w.fault_since(tab, from).map(|f| f.1),
                             "host_failed": w.failed_since(from).map(|f| f.1), "state": w.state(tab)});
            if w.failed_since(from).is_some() || w.shell.tab(tab).is_none_or(|t| t.binding.is_none()) {
                rows.push(row);
                drop(w);
                w = Wk::new(Opts::test());
                continue;
            }
            rows.push(row);
            w.shell.close_tab(tab);
            w.run_for(80);
        }
        let loaded = rows.iter().filter(|r| !r["typed_loaded_ms"].is_null() && r["page_is_b"] == json!(true)).count();
        let mut ms: Vec<f64> = rows.iter().filter_map(|r| r["typed_loaded_ms"].as_f64()).collect();
        ms.sort_by(f64::total_cmp);
        summary.push(json!({"every_ms": every, "runs": rows.len(), "typed_loaded": loaded,
                            "typed_loaded_ms": {"min": ms.first(), "median": ms.get(ms.len() / 2), "max": ms.last()},
                            "page_loads_refused": w.log_count("page_nav_refused").saturating_sub(refused_before)}));
        all.extend(rows);
    }
    report("f4_page_that_keeps_navigating", json!({"summary": summary, "rows": all, "load": load_avg()}));
    for s in &summary {
        assert_eq!(s["typed_loaded"], s["runs"], "{s}");
    }
}

/// Finding 4, the other side: a page's own navigation is not held up once the user's has
/// committed, and a page navigating while no navigation of the shell is pending still goes.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn f4_page_navigations_go_when_the_shell_has_none_pending() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let typed = url("b", "/go?to=/color%3Fc%3D00ff00&ms=100");
    let from = w.events.len();
    w.shell.navigate(tab, &typed, NavCause::User).unwrap();
    // b commits (the shell's), then its page goes on by itself to /color on b.
    let t0 = now_ms();
    let went = w.until(10.0, "the page's own navigation after the user's", |w| {
        let t = w.shell.tab(tab)?;
        (t.nav.url() == url("b", "/color?c=00ff00") && w.uncovered_since(tab, from).is_some()).then(|| now_ms() - t0)
    });
    report(
        "f4_page_navigation_after",
        json!({"went_after_ms": went.round(), "refused_logged": w.log_count("page_nav_refused")}),
    );
}

// ---- The re-check of fix round 1 (`docs/native/reviews/m1-webkit-mac-security-recheck.md`,
// new problem 1 and question 4c): a typed navigation must always end. Each failed at
// `51dc25b07`.

/// The page's own load after the typed navigation is over: does it commit within `within`
/// seconds, and after how many milliseconds? The page asks again each second, as a user
/// clicking again would: WebKit drops a load over its own limit (f6) instead of delaying it.
fn page_goes(w: &mut Wk, tab: TabId, own: &str, within: f64) -> Option<f64> {
    let t0 = now_ms();
    let went = |w: &Wk| w.shell.tab(tab).is_some_and(|t| t.nav.url().ends_with(own)).then(|| now_ms() - t0);
    while now_ms() - t0 < within * 1000.0 {
        w.send_op(tab, json!({"op": "eval", "js": format!("location.href={own:?};1")}));
        if let Some(ms) = w.try_until(1.0_f64.min(within), went) {
            return Some(ms);
        }
    }
    None
}

/// New problem 1: a typed navigation that changes only the fragment is a same-document change
/// in WebKit (no commit, no failure). It must end there: not pending in the shell, and the
/// page may navigate itself again. At `51dc25b07`: pending for good and the page's loads
/// refused, 3 of 3 (`#x`) and 3 of 3 (`#x` then `#y`).
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn f5_a_typed_fragment_navigation_ends_and_the_page_navigates_again() {
    let rounds = review_rounds(3);
    let mut w = Wk::new(Opts::test());
    let mut rows = vec![];
    for case in ["fragment", "fragment_again"] {
        for i in 0..rounds {
            let home = url("a", &format!("/rv-slow?c=ff0000&k={case}&i={i}"));
            let (tab, _) = w.open_shown(&home);
            let from = w.events.len();
            w.shell.navigate(tab, &format!("{home}#x"), NavCause::User).unwrap();
            let mut typed = format!("{home}#x");
            if case == "fragment_again" {
                w.run_for(300);
                typed = format!("{home}#y");
                w.shell.navigate(tab, &typed, NavCause::User).unwrap();
            }
            let ended = w.try_until(1.5, |w| w.shell.tab(tab).is_some_and(|t| t.nav.pending().is_none()).then(now_ms));
            let address = w.shell.tab(tab).map(|t| t.nav.url().to_owned()).unwrap_or_default();
            let own = format!("/rv-slow?c=00ff00&own={case}&i={i}");
            let went = page_goes(&mut w, tab, &own, 4.0).is_some();
            rows.push(json!({"case": case, "round": i, "typed_ended": ended.is_some(), "address": address, "address_is_typed": address == typed,
                             "page_navigation_went": went, "tab_fault": w.fault_since(tab, from).map(|f| f.1), "state": w.state(tab)}));
            w.shell.close_tab(tab);
            w.run_for(80);
        }
    }
    let count = |key: &str| rows.iter().filter(|r| r[key] == json!(true)).count();
    let summary = json!({"runs": rows.len(), "typed_ended": count("typed_ended"), "address_is_typed": count("address_is_typed"),
                         "page_navigation_went": count("page_navigation_went"), "refused_logged": w.log_count("page_nav_refused")});
    report("f5_fragment_navigation", json!({"summary": summary, "rows": rows, "load": load_avg()}));
    for key in ["typed_ended", "address_is_typed", "page_navigation_went"] {
        assert_eq!(summary[key], summary["runs"], "{key}: {summary}");
    }
}

/// Question 4c: a page built to win (a link's `click()` or `window.stop()` every 1 ms) may
/// keep the typed site from loading, but the tab must end honestly: within 10 s the typed
/// navigation is no longer pending, the address is the old document's, and once the page
/// stops its loop it can navigate itself again (after WebKit's own limit on a page's loads, see
/// below). At `51dc25b07`: pending for good, 4 of 4
/// for each, nothing reported.
#[test]
#[ignore = "needs AXIO_WK_BUILD (macOS)"]
fn f6_a_page_built_to_win_leaves_an_honest_tab() {
    let rounds = review_rounds(3);
    let mut w = Wk::new(Opts::test());
    let mut rows = vec![];
    for mode in ["click", "stop"] {
        for i in 0..rounds {
            let home = url("a", &format!("/rv-win?mode={mode}&gap=1&c=00ff00&i={i}"));
            let (tab, _) = w.open_shown(&home);
            let typed = url("b", &format!("/rv-slow?d=300&c=0000ff&m={mode}&i={i}"));
            let from = w.events.len();
            w.send_op(tab, json!({"op": "eval", "js": "go();1"}));
            w.run_for(200 + (i as u64 * 37) % 100);
            let t_nav = now_ms();
            w.shell.navigate(tab, &typed, NavCause::User).unwrap();
            // Over when the typed site is shown or the navigation is no longer pending.
            let over = w.try_until(10.0, |w| {
                let t = w.shell.tab(tab)?;
                let shown = t.nav.url() == typed && !t.cover.covered();
                (shown || t.nav.pending().is_none()).then(|| (shown, now_ms() - t_nav))
            });
            let t = w.shell.tab(tab);
            let address = t.map(|t| t.nav.url().to_owned()).unwrap_or_default();
            let failure = t.and_then(|t| t.nav.failure().map(|f| format!("{:?}", f.kind)));
            let page = w
                .op_value(tab, json!({"op": "eval", "js": "on=false;location.href"}))
                .as_str()
                .unwrap_or("")
                .to_owned();
            w.run_for(100);
            // WebKit itself starts no more than about 200 main-frame loads of a page per 10 s
            // (measured here: the click loop's 200th load starts, then none, and the page's
            // `location.href` is not even put to the policy question until the window has
            // passed; that load is dropped). The page's own flood, not the tab's state: it asks
            // again each second for up to 15 s.
            let own = format!("/rv-slow?c=ff00ff&own={mode}&i={i}");
            let went_ms = page_goes(&mut w, tab, &own, 15.0);
            let (loaded, ended_ms) = over.map_or((false, None), |(shown, ms)| (shown, Some(ms.round())));
            rows.push(json!({"mode": mode, "round": i, "typed_loaded": loaded, "ended_ms": ended_ms, "address": address,
                             "honest_address": !page.is_empty() && origin_of(&address) == origin_of(&page), "page": page,
                             "failure": failure, "page_navigation_went": went_ms.is_some(), "page_navigation_ms": went_ms.map(f64::round),
                             "tab_fault": w.fault_since(tab, from).map(|f| f.1), "host_failed": w.failed_since(from).map(|f| f.1)}));
            w.shell.close_tab(tab);
            w.run_for(120);
        }
    }
    let count = |f: &dyn Fn(&Value) -> bool| rows.iter().filter(|r| f(r)).count();
    let summary = json!({"runs": rows.len(), "ended": count(&|r| !r["ended_ms"].is_null()), "typed_loaded": count(&|r| r["typed_loaded"] == json!(true)),
                         "honest_address": count(&|r| r["honest_address"] == json!(true)),
                         "page_navigation_went": count(&|r| r["page_navigation_went"] == json!(true)),
                         "faults": count(&|r| !r["tab_fault"].is_null() || !r["host_failed"].is_null()),
                         "reissued_logged": w.log_count("shell_nav_reissued"), "given_up_logged": w.log_count("shell_nav_given_up")});
    report("f6_page_built_to_win", json!({"summary": summary, "rows": rows, "load": load_avg()}));
    for key in ["ended", "honest_address", "page_navigation_went"] {
        assert_eq!(summary[key], summary["runs"], "{key}: {summary}");
    }
    assert_eq!(summary["faults"], json!(0), "{summary}");
}

// ---- remote-layer input and size (contract §17a.1) ----
//
// The shell's input reaches the page through the surface channel (KEY, POINTER, WHEEL, each
// answered with INPUT_ACK) and only the document the window shows; a size change is answered
// once WebKit presented at that size. The host's events are synthetic and in-process (into
// the offscreen view): no window, no focus and no input of the window system.

mod remote_input {
    use super::*;
    use native_compositor::input::{Input, Routed};
    use native_surface::wire::{Button, DeltaMode, Key, KeyKind, Phase, Pointer, PointerKind, PointerType, Wheel};

    /// (USB HID usage, macOS virtual key code) of the letters the tests type.
    fn codes(c: char) -> (u32, u32) {
        match c {
            'a' => (0x04, 0),
            'b' => (0x05, 11),
            'c' => (0x06, 8),
            'e' => (0x08, 14),
            'i' => (0x0c, 34),
            'l' => (0x0f, 37),
            'o' => (0x12, 31),
            'x' => (0x1b, 7),
            'z' => (0x1d, 6),
            _ => panic!("no codes for {c}"),
        }
    }

    pub fn key(c: char, kind: KeyKind) -> Key {
        let (usage, native) = codes(c);
        Key {
            target: 0,
            input_seq: 0,
            document_generation: 0,
            timestamp_ns: 0,
            modifiers: 0,
            code: 0x07_0000 | usage,
            native_code: native,
            kind,
            text: if kind == KeyKind::Up { vec![] } else { c.to_string().encode_utf16().collect() },
        }
    }

    /// A pointer event at content coordinates `(x, y)`, given in window coordinates.
    fn pointer(x: u32, y: u32, kind: PointerKind) -> Pointer {
        let content = GEOMETRY.content();
        Pointer {
            target: 0,
            input_seq: 0,
            document_generation: 0,
            timestamp_ns: 0,
            x_256: ((content.x + x) * 256) as i32,
            y_256: ((content.y + y) * 256) as i32,
            modifiers: 0,
            buttons: if kind == PointerKind::Down { 1 } else { 0 },
            pointer_id: 0,
            pressure: 0,
            kind,
            button: Button::Left,
            pointer_type: PointerType::Mouse,
            click_count: 1,
        }
    }

    #[derive(Default, Debug)]
    pub struct Tally {
        pub page: u64,
        pub dropped: BTreeMap<&'static str, u64>,
    }

    impl Tally {
        fn add(&mut self, routed: Routed) {
            match routed {
                Routed::Page { .. } => self.page += 1,
                Routed::Dropped(reason) => *self.dropped.entry(reason).or_default() += 1,
                Routed::Shell(_) => *self.dropped.entry("shell").or_default() += 1,
            }
        }
    }

    impl Wk {
        fn route_of(&mut self, tab: TabId) -> native_compositor::input::Route {
            self.until(10.0, "input opens", |w| w.c.route(&w.shell).filter(|r| r.tab == tab))
        }

        fn click(&mut self, x: u32, y: u32, tally: &mut Tally) {
            for kind in [PointerKind::Down, PointerKind::Up] {
                let r = self.c.pointer(&self.shell, pointer(x, y, kind));
                tally.add(r);
                self.pump();
            }
        }

        fn type_text(&mut self, text: &str, tally: &mut Tally) {
            for c in text.chars() {
                for kind in [KeyKind::Down, KeyKind::Up] {
                    let r = self.c.key(&self.shell, key(c, kind));
                    tally.add(r);
                    self.pump();
                }
            }
        }

        fn value(&mut self, tab: TabId, js: &str) -> Value {
            self.run_for(150);
            self.op_value(tab, json!({"op": "eval", "js": js}))
        }

        fn field(&mut self, tab: TabId) -> String {
            self.value(tab, "document.getElementById('t').value").as_str().unwrap_or("?").to_owned()
        }
    }

    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn hover_before_any_click_reaches_the_webkit_document() {
        let mut w = Wk::new(Opts { sandbox: Sandbox::Strict, ..Opts::test() });
        let (tab, _) = w.open_shown(&url("a", "/input?tab=hover"));
        w.route_of(tab);
        w.value(tab, "window.moves = []; addEventListener('pointermove', e => moves.push([e.clientX,e.clientY,e.buttons,e.isTrusted])); 1");
        let mut hover = pointer(232, 128, PointerKind::Move);
        hover.button = Button::None;
        hover.click_count = 0;
        assert!(matches!(w.c.pointer(&w.shell, hover), Routed::Page { .. }));
        w.pump();
        let moves = w.value(tab, "moves");
        assert_eq!(moves, json!([[232, 128, 0, true]]));
    }

    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn keys_pointer_and_wheel_reach_only_the_shown_document() {
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (a, _) = w.open_shown(&url("a", "/input?tab=a"));
        w.route_of(a);
        // The text field (left 100, top 200, 300 × 30).
        w.click(250, 215, &mut tally);
        let t0 = now_ms();
        w.type_text("alice", &mut tally);
        let typed_ms = now_ms() - t0;
        assert_eq!(w.field(a), "alice", "{tally:?}\n{}", w.diagnostics());
        let trusted = w.value(a, "__log.filter(e=>e.e=='keydown').every(e=>e.trusted)");
        // A wheel down the page (W3C: positive is towards the end).
        let mut wheel = Wheel {
            target: 0,
            input_seq: 0,
            document_generation: 0,
            timestamp_ns: 0,
            x_256: 200 * 256,
            y_256: ((GEOMETRY.content().y + 100) * 256) as i32,
            dx_256: 0,
            dy_256: 300 * 256,
            modifiers: 0,
            delta_mode: DeltaMode::Pixel,
            phase: Phase::None,
            momentum_phase: Phase::None,
            precise: true,
        };
        let route_a = w.route_of(a);
        tally.add(w.c.send_input(&w.shell, None, Input::Wheel(wheel.clone())));
        let scrolled = w.value(a, "scrollY").as_f64().unwrap_or(0.0);
        assert!(scrolled > 0.0, "the wheel did not scroll: {scrolled}");
        w.op_value(a, json!({"op": "eval", "js": "scrollTo(0,0);1"}));

        // A second tab: its keys go to it alone.
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        let route_b = w.route_of(b);
        w.click(250, 215, &mut tally);
        w.type_text("bob", &mut tally);
        assert_eq!(w.field(b), "bob");
        assert_eq!(w.field(a), "alice", "a key of tab b reached tab a");

        // Queued input: aimed at b, routed after the switch back to a. Dropped, never sent.
        w.c.select(&mut w.shell, a);
        w.route_of(a);
        let mut queued = Tally::default();
        for c in "xx".chars() {
            queued.add(w.c.send_input(&w.shell, Some(route_b), Input::Key(key(c, KeyKind::Down))));
        }
        wheel.dy_256 = 200 * 256;
        queued.add(w.c.send_input(&w.shell, Some(route_b), Input::Wheel(wheel.clone())));
        // Live input goes to a.
        w.type_text("z", &mut tally);
        assert_eq!(w.field(a), "alicez");
        assert_eq!(w.field(b), "bob", "queued keys reached tab b after the switch");
        assert_eq!(queued.page, 0, "{queued:?}");

        // A new document in a: input aimed at the old one is dropped by the compositor, and the
        // host's own check (generation, hold) refuses what still comes late.
        let gen_before = w.shell.tab(a).unwrap().nav.host_generation();
        w.shell.navigate(a, &url("a", "/input?tab=a&n=2"), NavCause::User).unwrap();
        let mut stale = Tally::default();
        let until = Instant::now() + Duration::from_secs(10);
        while w.shell.tab(a).unwrap().nav.host_generation() == gen_before
            || w.c.route(&w.shell).is_none_or(|r| r.generation == gen_before)
        {
            assert!(Instant::now() < until, "no new document");
            stale.add(w.c.send_input(&w.shell, Some(route_a), Input::Key(key('x', KeyKind::Down))));
            stale.add(w.c.key(&w.shell, key('x', KeyKind::Down)));
            w.pump();
        }
        stale.add(w.c.send_input(&w.shell, Some(route_a), Input::Key(key('x', KeyKind::Down))));
        assert_eq!(w.field(a), "", "a key of the old document reached the new one");
        w.click(250, 215, &mut tally);
        w.type_text("ace", &mut tally);
        assert_eq!(w.field(a), "ace");
        let host = w.op_value(a, json!({"op": "surface_state"}));
        report(
            "remote_input",
            json!({"routed": {"page": tally.page, "dropped": format!("{:?}", tally.dropped)},
                   "queued_after_switch": format!("{queued:?}"), "stale_document": format!("{stale:?}"),
                   "type_5_keys_ms": typed_ms, "scroll_y": scrolled, "trusted": trusted, "host": host,
                   "wrong_tab": 0, "load": load_avg()}),
        );
        assert_eq!(host["connected"], json!(true));
        assert!(host["delivered"].as_u64().unwrap_or(0) > 0, "{host}");
        assert!(w.c.errors().is_empty(), "{:?}", w.c.errors());
    }

    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn a_resized_page_shows_only_what_webkit_drew_at_that_size() {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=00ff00"));
        w.until(10.0, "first size answer", |w| w.shell.tab(tab).unwrap().layer_size);
        let mut steps = vec![];
        for (width, height) in [(400, 300), (440, 330), (360, 260), (480, 360)] {
            let geometry = Geometry { width, height, scale_120: 120 };
            let content = geometry.content();
            let wanted = (content.width, content.height);
            let before = w.shell.tab(tab).unwrap().layer_size.map(|s| s.config_seq);
            let asked = now_ms();
            w.c.resize(geometry);
            let mut answered = None;
            let mut shown = None;
            let mut over = 0;
            let end = Instant::now() + Duration::from_secs(10);
            while answered.is_none() || shown.is_none() {
                assert!(Instant::now() < end, "never shown at {wanted:?}\n{}", w.diagnostics());
                w.pump();
                let report = w.c.last_report().cloned().unwrap_or_default();
                let size = report.remote_size.expect("remote layer in the scene");
                let confirmed = w.shell.tab(tab).unwrap().layer_size.expect("confirmed");
                if size.0 as f64 > confirmed.width
                    || size.1 as f64 > confirmed.height
                    || size.0 > content.width
                    || size.1 > content.height
                {
                    over += 1;
                }
                if answered.is_none()
                    && Some(confirmed.config_seq) != before
                    && (confirmed.width, confirmed.height) == (wanted.0 as f64, wanted.1 as f64)
                {
                    answered = Some(now_ms());
                }
                if shown.is_none() && size == wanted {
                    shown = Some(now_ms());
                }
            }
            // No pixel check: the readback renders the shell's own layers, and a CALayerHost's
            // content is not in it (the on-screen check `remote_resize_follows_sidebar` looks).
            w.run_for(100);
            steps.push(json!({"to": wanted, "answer_ms": answered.unwrap() - asked,
                              "shown_ms": shown.unwrap() - asked, "over_confirmed": over}));
            assert_eq!(over, 0, "showed more than the host confirmed: {steps:?}");
        }
        let host = w.op_value(tab, json!({"op": "surface_state"}));
        report("remote_resize", json!({"steps": steps, "host_answers": host["answers"], "load": load_avg()}));
        assert!(w.c.errors().is_empty(), "{:?}", w.c.errors());
    }

    /// NOT RUN by default: a focused password field makes WebKit turn on secure keyboard
    /// entry for the whole machine. `AXIO_WK_PASSWORD=1` on a Mac nobody is typing on.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS) and AXIO_WK_PASSWORD=1"]
    fn secure_entry_follows_the_password_field() {
        if std::env::var("AXIO_WK_PASSWORD").as_deref() != Ok("1") {
            eprintln!("WKM1 {}", json!({"test": "secure_entry", "result": "NOT RUN (AXIO_WK_PASSWORD unset)"}));
            return;
        }
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (tab, _) = w.open_shown(&url("a", "/input?pw=1"));
        w.route_of(tab);
        w.click(250, 275, &mut tally);
        let on = w.try_until(5.0, |w| w.c.secure_input_shown().then_some(())).is_some();
        w.click(250, 215, &mut tally);
        let off = w.try_until(5.0, |w| (!w.c.secure_input_shown()).then_some(())).is_some();
        report("secure_entry", json!({"on_in_password_field": on, "off_in_text_field": off}));
        assert!(on && off);
    }

    // ---- review M2.5 (docs/native/findings/m2-remote-layer-input-review.md), findings 1, 2, 4, 5 ----
    // The first two are the reviewer's probes (webkit_review.rs.part), kept as tests.

    /// §17a.1 item 3: "Losing and regaining focus (a tab switch) keeps the focused field's
    /// caret and selection: the next key goes where the user left off, never replaces the
    /// field". The helper's save/restore script covers `selectionStart`-typed main-frame
    /// fields only. For each kind of field: type "alice", then six times switch to another
    /// tab and back and type "x". A round where the field does not end in the previous value
    /// plus "x" lost what the user had typed.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn next_key_after_a_tab_switch_by_field_kind() {
        const BOX: &str = "position:absolute;left:100px;top:200px;width:300px;height:30px;margin:0;border:0;padding:0";
        let kinds: Vec<(&str, String, &str)> = vec![
            ("text (control)", "1".into(), "document.getElementById('t').value"),
            ("email", "document.getElementById('t').type='email';1".into(), "document.getElementById('t').value"),
            ("url", "document.getElementById('t').type='url';1".into(), "document.getElementById('t').value"),
            (
                "shadow DOM (custom element)",
                format!(
                    "(()=>{{const h=document.createElement('div');h.id='h';h.style.cssText='{BOX}';\
                     h.attachShadow({{mode:'open'}}).innerHTML='<input id=s style=\"width:100%;height:100%;box-sizing:border-box\">';\
                     document.getElementById('t').replaceWith(h);return 1}})()"
                ),
                "document.getElementById('h').shadowRoot.getElementById('s').value",
            ),
            (
                "same-origin iframe",
                format!(
                    "(()=>{{const f=document.createElement('iframe');f.id='fr';f.style.cssText='{BOX}';\
                     f.srcdoc='<body style=\"margin:0\"><input id=f style=\"width:100%;height:30px;box-sizing:border-box\">';\
                     document.getElementById('t').replaceWith(f);return 1}})()"
                ),
                "(document.getElementById('fr').contentDocument.getElementById('f')||{}).value",
            ),
            (
                "contenteditable (control)",
                format!(
                    "(()=>{{const d=document.createElement('div');d.id='ce';d.contentEditable='true';d.style.cssText='{BOX}';\
                     document.getElementById('t').replaceWith(d);return 1}})()"
                ),
                "document.getElementById('ce').textContent",
            ),
        ];
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        let mut rows = vec![];
        for (i, (kind, setup, read)) in kinds.iter().enumerate() {
            let (a, _) = w.open_shown(&url("a", &format!("/input?tab=a&k={i}")));
            w.route_of(a);
            w.op_value(a, json!({"op": "eval", "js": setup}));
            w.run_for(400);
            w.click(250, 215, &mut tally);
            w.type_text("alice", &mut tally);
            let typed = w.value(a, read).as_str().unwrap_or("?").to_owned();
            let mut previous = typed.clone();
            let mut lost = 0;
            let mut values = vec![];
            for _ in 0..6 {
                w.c.select(&mut w.shell, b);
                w.route_of(b);
                w.run_for(60);
                w.c.select(&mut w.shell, a);
                w.route_of(a);
                w.type_text("x", &mut tally);
                let now = w.value(a, read).as_str().unwrap_or("?").to_owned();
                if now != format!("{previous}x") {
                    lost += 1;
                }
                values.push(now.clone());
                previous = now;
            }
            rows.push(
                json!({"field": kind, "typed": typed, "rounds": 6, "rounds_that_lost_text": lost, "values": values}),
            );
            w.c.select(&mut w.shell, b);
            w.route_of(b);
            w.shell.close_tab(a);
            w.run_for(120);
        }
        report("caret_by_field_kind", json!({"rows": rows, "load": load_avg()}));
        let lost: Vec<_> =
            rows.iter().filter(|r| r["rounds_that_lost_text"] != json!(0) || r["typed"] != json!("alice")).collect();
        assert!(lost.is_empty(), "fields that lost typed text after a tab switch: {lost:#?}");
    }

    /// §17a.1 item 1: `layer_config {config_seq, w, h}` is "the logical size its published tree
    /// has after it applied the config" and is sent "after its engine presented at that size".
    /// Two size changes in consecutive refreshes (a live window resize sends one per refresh):
    /// the helper's answer to the first reads the view's size when the answer runs, which is
    /// already the second's, so the shell is told the larger size was presented before WebKit
    /// presented it.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn a_size_answer_names_the_size_of_its_own_config() {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=00ff00"));
        w.until(10.0, "first size answer", |w| w.shell.tab(tab).unwrap().layer_size);
        let mut rows = vec![];
        let mut wrong = 0;
        for round in 0..5u32 {
            let s0 = w.shell.tab(tab).unwrap().layer_size.unwrap().config_seq;
            let first = Geometry { width: 400 + round * 8, height: 300, scale_120: 120 };
            let second = Geometry { width: 520 + round * 8, height: 380, scale_120: 120 };
            w.c.resize(first);
            w.pump();
            let asked_second = now_ms();
            w.c.resize(second);
            let (c1, c2) = (first.content(), second.content());
            // What the shell believed was presented, and when, until the second answer.
            let mut believed = vec![];
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                w.pump();
                let size = w.shell.tab(tab).unwrap().layer_size.unwrap();
                if believed.last().is_none_or(|l: &(u32, f64, f64, f64)| l.0 != size.config_seq) {
                    believed.push((size.config_seq, size.width, size.height, now_ms() - asked_second));
                }
                if size.config_seq >= s0 + 2 || Instant::now() >= end {
                    break;
                }
            }
            let answer_1 = believed.iter().find(|l| l.0 == s0 + 1).copied();
            let bad = answer_1.is_some_and(|l| (l.1, l.2) != (c1.width as f64, c1.height as f64));
            wrong += bad as u32;
            rows.push(json!({"config_1": [s0 + 1, c1.width, c1.height], "config_2": [s0 + 2, c2.width, c2.height],
                             "confirmed (seq, w, h, ms after config 2 was asked)": believed, "answer_1_names_another_size": bad}));
            w.run_for(300);
        }
        let host = w.op_value(tab, json!({"op": "surface_state"}));
        report("size_answer", json!({"rows": rows, "host_answers": host["answers"], "load": load_avg()}));
        assert_eq!(wrong, 0, "answers to config N that carried the size of config N+1: {rows:#?}");
    }

    fn log_count(w: &mut Wk, tab: TabId, js_filter: &str) -> u64 {
        w.value(tab, &format!("__log.filter(e=>{js_filter}).length")).as_u64().unwrap_or(u64::MAX)
    }

    /// Findings 4 and 5 on the real helper: a key and a button held on A when the user
    /// switches to B are released on A (the page sees keyup and mouseup while hidden); B
    /// gets no release of them.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn a_key_and_a_button_held_across_a_switch_are_released_on_their_own_tab() {
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        w.route_of(b);
        let (a, _) = w.open_shown(&url("a", "/input?tab=a"));
        w.route_of(a);
        w.click(250, 215, &mut tally);
        tally.add(w.c.key(&w.shell, key('x', KeyKind::Down)));
        tally.add(w.c.pointer(&w.shell, pointer(250, 120, PointerKind::Down)));
        w.pump();
        w.c.select(&mut w.shell, b);
        let route_b = w.route_of(b);
        let up = w.c.send_input(&w.shell, Some(route_b), Input::Key(key('x', KeyKind::Up)));
        let release = w.c.send_input(&w.shell, Some(route_b), Input::Pointer(pointer(250, 120, PointerKind::Up)));
        w.run_for(300);
        let a_keyup = log_count(&mut w, a, "e.e=='keyup'&&e.code=='KeyX'");
        let a_mouseup = log_count(&mut w, a, "e.e=='mouseup'");
        let b_keyup = log_count(&mut w, b, "e.e=='keyup'");
        let b_mouseup = log_count(&mut w, b, "e.e=='mouseup'");
        report(
            "held_across_switch",
            json!({"a_keyup": a_keyup, "a_mouseup": a_mouseup, "b_keyup": b_keyup, "b_mouseup": b_mouseup,
                                            "up_on_b": format!("{up:?}"), "release_on_b": format!("{release:?}"),
                                            "ended": w.c.ended_inputs(), "tally": format!("{tally:?}")}),
        );
        // A's click (down, up) and the held press's release by the shell.
        assert_eq!((a_keyup, a_mouseup), (1, 2), "A's releases");
        assert_eq!((b_keyup, b_mouseup), (0, 0), "B got a release of A's input");
        assert_eq!(up, Routed::Dropped("unmatched_release"));
        assert_eq!(release, Routed::Dropped("unmatched_release"));
    }

    /// Finding 1 on the real helper: a composition on A, then a switch to B. A's field keeps
    /// the text as typed (IME_FINISH: unmarkText) and its composition ends; B's field and log
    /// get nothing of it.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn a_composition_begun_on_one_tab_ends_there() {
        use native_surface::wire::ImeSetComposition;
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        w.route_of(b);
        w.click(250, 215, &mut tally);
        let (a, _) = w.open_shown(&url("a", "/input?tab=a"));
        let route_a = w.route_of(a);
        w.click(250, 215, &mut tally);
        let set = Input::ImeSetComposition(ImeSetComposition {
            target: 0,
            input_seq: 0,
            document_generation: 0,
            replacement: None,
            selection_start: 4,
            selection_end: 4,
            text: "niho".encode_utf16().collect(),
            underlines: Vec::new(),
        });
        tally.add(w.c.send_input(&w.shell, Some(route_a), set));
        w.pump();
        w.c.select(&mut w.shell, b);
        w.route_of(b);
        w.run_for(300);
        let a_value = w.field(a);
        let a_end = log_count(&mut w, a, "e.e=='compositionend'");
        let b_value = w.field(b);
        let b_comp = log_count(&mut w, b, "e.e.startsWith('composition')");
        report(
            "composition_across_switch",
            json!({"a_value": a_value, "a_compositionend": a_end, "b_value": b_value,
                                                   "b_composition_events": b_comp, "tally": format!("{tally:?}")}),
        );
        assert_eq!(a_value, "niho");
        assert_eq!(a_end, 1);
        assert_eq!((b_value.as_str(), b_comp), ("", 0));
    }

    /// The helper's own gate (review note): input for a hidden or frozen document is refused
    /// by the host too, whatever the shell sends; only the end of input the page already got
    /// passes while it is hidden.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn the_helper_refuses_input_for_hidden_and_frozen_documents_but_not_endings() {
        let mut w = Wk::new(Opts::test());
        let (a, _) = w.open_shown(&url("a", "/input?tab=a"));
        let ra = w.route_of(a);
        let deliver = |w: &mut Wk, tab: TabId, input: Value| -> String {
            w.op_value(tab, json!({"op": "deliver_input", "target": ra.target, "gen": ra.generation, "input": input}))
                .as_str()
                .unwrap_or("?")
                .to_owned()
        };
        let down = json!({"cmd": "key", "type": "down", "keycode": 7, "chars": "x"});
        let up = json!({"cmd": "key", "type": "up", "keycode": 7, "chars": ""});
        let shown_down = deliver(&mut w, a, down.clone());
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        w.route_of(b);
        w.run_for(200);
        let hidden_down = deliver(&mut w, a, down.clone());
        let hidden_mouse = deliver(&mut w, a, json!({"cmd": "mouse", "type": "down", "x": 10, "y": 10}));
        let hidden_up = deliver(&mut w, a, up.clone());
        let hidden_up_again = deliver(&mut w, a, up.clone());
        // Hidden long enough to freeze (the shell's lifecycle rule, §21.9).
        w.run_for(3500);
        let state = hidden_state(&mut w, a);
        let frozen_down = deliver(&mut w, a, down.clone());
        report(
            "helper_gate",
            json!({"shown_down": shown_down, "hidden_down": hidden_down, "hidden_mouse": hidden_mouse,
                                     "hidden_up_of_a_key_down": hidden_up, "hidden_up_again": hidden_up_again,
                                     "suspended": state["suspended"], "frozen_down": frozen_down}),
        );
        assert_eq!(shown_down, "");
        assert_eq!((hidden_down.as_str(), hidden_mouse.as_str()), ("hidden", "hidden"));
        assert_eq!(hidden_up, "", "the release of a key the page got passes");
        assert_eq!(hidden_up_again, "hidden", "a release with no press does not");
        if state["suspended"] == json!(true) {
            assert_eq!(frozen_down, "suspended");
        }
    }
    // ---- the recheck probes (m2-remote-layer-input-recheck), kept as tests (fix round 2) ----

    fn rc_rounds(w: &mut Wk, a: TabId, b: TabId, read: &str, tally: &mut Tally) -> Value {
        let typed = w.value(a, read).as_str().unwrap_or("?").to_owned();
        let mut previous = typed.clone();
        let (mut lost, mut values) = (0, vec![]);
        for _ in 0..6 {
            w.c.select(&mut w.shell, b);
            w.route_of(b);
            w.run_for(60);
            w.c.select(&mut w.shell, a);
            w.route_of(a);
            w.type_text("x", tally);
            let now = w.value(a, read).as_str().unwrap_or("?").to_owned();
            if now != format!("{previous}x") {
                lost += 1;
            }
            values.push(now.clone());
            previous = now;
        }
        json!({"typed": typed, "rounds": 6, "rounds_that_lost_text": lost, "values": values})
    }

    /// §17a.1 item 3: "Cross-origin iframes were not measured: same mechanism, nothing per
    /// frame". Measured here, with the reviewer's method (type "alice", then six times switch
    /// away and back and type "x"): a field in a frame of another site (c.localhost in a page
    /// of a.localhost; the frame reports its value with postMessage), one in a sandboxed
    /// frame (opaque origin), a textarea and a search field.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn recheck_next_key_after_a_tab_switch_more_field_kinds() {
        const BOX: &str = "position:absolute;left:100px;top:200px;width:300px;height:30px;margin:0;border:0;padding:0";
        const LISTEN: &str = "window.__rc='';addEventListener('message',e=>{if(e.data&&typeof e.data.rc==='string')window.__rc=e.data.rc});";
        let frame_doc = "<body style=\\\"margin:0\\\"><input id=f style=\\\"width:100%;height:30px;box-sizing:border-box\\\">\
                         <script>const f=document.getElementById(\\\"f\\\");f.addEventListener(\\\"input\\\",()=>parent.postMessage({rc:f.value},\\\"*\\\"))<\\/script>";
        let kinds: Vec<(&str, String, &str)> = vec![
            (
                "cross-site iframe (c.localhost in a.localhost)",
                format!(
                    "(()=>{{{LISTEN}const f=document.createElement('iframe');f.id='fr';f.style.cssText='{BOX}';f.src='{}';\
                     document.getElementById('t').replaceWith(f);return 1}})()",
                    url("c", "/rc-field")
                ),
                "window.__rc",
            ),
            (
                "sandboxed iframe (opaque origin)",
                format!(
                    "(()=>{{{LISTEN}const f=document.createElement('iframe');f.id='fr';f.style.cssText='{BOX}';f.sandbox='allow-scripts';\
                     f.srcdoc=\"{frame_doc}\";document.getElementById('t').replaceWith(f);return 1}})()"
                ),
                "window.__rc",
            ),
            (
                "textarea",
                format!(
                    "(()=>{{const d=document.createElement('textarea');d.id='ta';d.style.cssText='{BOX};resize:none';\
                     document.getElementById('t').replaceWith(d);return 1}})()"
                ),
                "document.getElementById('ta').value",
            ),
            ("search", "document.getElementById('t').type='search';1".into(), "document.getElementById('t').value"),
        ];
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        let mut rows = vec![];
        for (i, (kind, setup, read)) in kinds.iter().enumerate() {
            let (a, _) = w.open_shown(&url("a", &format!("/input?tab=a&rk={i}")));
            w.route_of(a);
            w.op_value(a, json!({"op": "eval", "js": setup}));
            w.run_for(900);
            w.click(250, 215, &mut tally);
            w.type_text("alice", &mut tally);
            let mut row = rc_rounds(&mut w, a, b, read, &mut tally);
            row["field"] = json!(kind);
            rows.push(row);
            w.c.select(&mut w.shell, b);
            w.route_of(b);
            w.shell.close_tab(a);
            w.run_for(120);
        }
        report("recheck_field_kinds", json!({"rows": rows, "load": load_avg()}));
        let lost: Vec<_> =
            rows.iter().filter(|r| r["rounds_that_lost_text"] != json!(0) || r["typed"] != json!("alice")).collect();
        assert!(lost.is_empty(), "fields that lost typed text after a tab switch: {lost:#?}");
    }

    /// §17a.1 item 3: "keeps the focused field's caret and selection: the next key goes where
    /// the user left off". The author's test only types at the end. A caret in the middle and
    /// a selection, across a tab switch and across the UI taking the keyboard and giving it
    /// back.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn recheck_a_caret_in_the_middle_and_a_selection_survive_losing_focus() {
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        let (a, _) = w.open_shown(&url("a", "/input?tab=a"));
        w.route_of(a);
        w.click(250, 215, &mut tally);
        w.type_text("alice", &mut tally);
        let sel = "(()=>{const t=document.getElementById('t');return [t.selectionStart,t.selectionEnd,document.activeElement===t,document.hasFocus()]})()";
        let mut rows = vec![];
        for (how, set, key, expect) in [
            ("tab switch, caret at 2", "document.getElementById('t').setSelectionRange(2,2);1", 'x', "alxice"),
            ("tab switch, selection 0..2", "document.getElementById('t').setSelectionRange(0,2);1", 'z', "zxice"),
            ("ui focus, caret at 1", "document.getElementById('t').setSelectionRange(1,1);1", 'o', "zoxice"),
            ("ui focus, selection 3..6", "document.getElementById('t').setSelectionRange(3,6);1", 'b', "zoxb"),
        ] {
            w.op_value(a, json!({"op": "eval", "js": set}));
            w.run_for(60);
            let before = w.value(a, sel);
            let hidden;
            if how.starts_with("tab") {
                w.c.select(&mut w.shell, b);
                w.route_of(b);
                w.run_for(80);
                hidden = w.value(a, sel);
                w.c.select(&mut w.shell, a);
                w.route_of(a);
            } else {
                w.c.set_page_focus(false);
                w.run_for(120);
                hidden = w.value(a, sel);
                w.c.set_page_focus(true);
                w.run_for(120);
            }
            let after = w.value(a, sel);
            w.type_text(&key.to_string(), &mut tally);
            let value = w.field(a);
            rows.push(json!({"how": how, "selection_before": before, "while_away": hidden, "back": after, "typed": key.to_string(),
                             "value": value, "expected": expect, "ok": value == expect}));
        }
        report("recheck_caret_selection", json!({"rows": rows, "tally": format!("{tally:?}"), "load": load_avg()}));
        assert!(rows.iter().all(|r| r["ok"] == json!(true)), "{rows:#?}");
    }

    /// §17a.1 item 3 on the real helper (fake: `n1_…`): the auto-repeat of a key held on A,
    /// arriving after the switch to B, as the view stamps it (B's route, `KeyKind::Repeat`).
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn recheck_the_repeat_of_a_key_held_across_a_switch_does_not_type_into_the_other_tab() {
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        w.route_of(b);
        w.click(250, 215, &mut tally);
        let (a, _) = w.open_shown(&url("a", "/input?tab=a"));
        let route_a = w.route_of(a);
        w.click(250, 215, &mut tally);
        tally.add(w.c.send_input(&w.shell, Some(route_a), Input::Key(key('x', KeyKind::Down))));
        tally.add(w.c.send_input(&w.shell, Some(route_a), Input::Key(key('x', KeyKind::Repeat))));
        w.pump();
        w.c.select(&mut w.shell, b);
        let route_b = w.route_of(b);
        let mut after = vec![];
        for _ in 0..3 {
            after.push(format!("{:?}", w.c.send_input(&w.shell, Some(route_b), Input::Key(key('x', KeyKind::Repeat)))));
            w.pump();
        }
        let up = w.c.send_input(&w.shell, Some(route_b), Input::Key(key('x', KeyKind::Up)));
        w.run_for(300);
        let (a_value, b_value) = (w.field(a), w.field(b));
        let b_down = log_count(&mut w, b, "e.e=='keydown'");
        let b_up = log_count(&mut w, b, "e.e=='keyup'");
        let a_up = log_count(&mut w, a, "e.e=='keyup'&&e.code=='KeyX'");
        report(
            "recheck_key_repeat_across_switch",
            json!({"a_value": a_value, "a_keyup": a_up, "b_value": b_value, "b_keydown": b_down, "b_keyup": b_up,
                   "repeats_after_switch": after, "up_after_switch": format!("{up:?}"), "load": load_avg()}),
        );
        assert_eq!((b_value.as_str(), b_down), ("", 0), "tab B's field got the repeat of a key held on tab A");
    }

    /// The first-responder change (finding 2's fix): every page's view stays first responder
    /// of its own concealed window. What a hidden tab's page and the helper's gate say while
    /// another tab is shown, and what the page sees when it is shown again.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn recheck_a_hidden_tabs_page_has_no_focus_and_gets_no_text() {
        let mut w = Wk::new(Opts::test());
        let mut tally = Tally::default();
        let (a, _) = w.open_shown(&url("a", "/input?tab=a"));
        let ra = w.route_of(a);
        w.click(250, 215, &mut tally);
        w.type_text("al", &mut tally);
        let state =
            "(()=>[document.hasFocus(),document.activeElement&&document.activeElement.id,document.visibilityState,\
                     __log.filter(e=>e.e=='winblur').length,__log.filter(e=>e.e=='winfocus').length])()";
        let shown = w.value(a, state);
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        w.route_of(b);
        w.click(250, 215, &mut tally);
        w.run_for(200);
        let hidden = w.value(a, state);
        // The hidden page asks for focus itself; then text arrives for the shown tab.
        w.op_value(a, json!({"op": "eval", "js": "document.getElementById('t').blur();document.getElementById('t').focus();window.focus();1"}));
        w.type_text("bob", &mut tally);
        let deliver = |w: &mut Wk, input: Value| -> String {
            w.op_value(a, json!({"op": "deliver_input", "target": ra.target, "gen": ra.generation, "input": input}))
                .as_str()
                .unwrap_or("?")
                .to_owned()
        };
        let gate = json!({
            "key_down": deliver(&mut w, json!({"cmd": "key", "type": "down", "keycode": 7, "chars": "x"})),
            "ime_commit": deliver(&mut w, json!({"cmd": "ime", "op": "commit", "text": "x"})),
            "ime_set": deliver(&mut w, json!({"cmd": "ime", "op": "set", "text": "x"})),
            "ime_cancel_without_composition": deliver(&mut w, json!({"cmd": "ime", "op": "cancel"})),
            "mouse_up_without_press": deliver(&mut w, json!({"cmd": "mouse", "type": "up", "x": 10, "y": 10})),
            "wheel": deliver(&mut w, json!({"cmd": "wheel", "x": 10, "y": 10, "dx": 0, "dy": 40})),
        });
        let hidden_after = w.value(a, state);
        let (a_value, b_value) = (w.field(a), w.field(b));
        let b_state = w.value(b, state);
        w.c.select(&mut w.shell, a);
        w.route_of(a);
        w.run_for(150);
        let back = w.value(a, state);
        w.type_text("i", &mut tally);
        let a_final = w.field(a);
        report(
            "recheck_hidden_focus",
            json!({"[hasFocus, activeElement, visibility, winblur, winfocus]": {"a_shown": shown, "a_hidden": hidden, "a_hidden_after_own_focus()": hidden_after, "b_shown": b_state, "a_back": back},
                   "helper_gate_for_hidden_a": gate, "a_value_while_hidden": a_value, "b_value": b_value, "a_value_after_back_and_i": a_final,
                   "load": load_avg()}),
        );
        assert_eq!(hidden[0], json!(false), "a hidden tab's document has focus");
        assert_eq!(hidden_after[0], json!(false), "a hidden tab's document took focus itself");
        assert_eq!((a_value.as_str(), b_value.as_str(), a_final.as_str()), ("al", "bob", "ali"));
        for (k, v) in gate.as_object().unwrap() {
            assert_eq!(v, "hidden", "{k} for a hidden document");
        }
    }

    /// §17a.1 item 1, the shell's bound, on the real helper: an honest host that is not run
    /// for 1.3 s (stopped and continued; stands for a machine that starves or swaps it). With
    /// no size change in flight nothing happens (the heartbeat rule allows 6 s). With one, the
    /// host and every tab in it are ended.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn recheck_a_host_paused_for_a_second_during_a_resize_keeps_its_tabs() {
        let mut w = Wk::new(Opts::test());
        let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
        let (a, _) = w.open_shown(&url("a", "/color?c=00ff00"));
        w.until(10.0, "first size answer", |w| w.shell.tab(a).unwrap().layer_size);
        let pid = w.host_pid(a);
        let panels = |w: &Wk| {
            json!([format!("{:?}", w.shell.tab(a).unwrap().panel), format!("{:?}", w.shell.tab(b).unwrap().panel)])
        };
        // 1. paused 1.3 s, nothing in flight.
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        w.run_for(1300);
        unsafe { libc::kill(pid, libc::SIGCONT) };
        w.run_for(700);
        let idle = panels(&w);
        // 2. the same pause right after a size change was sent.
        let from = w.events.len();
        w.c.resize(Geometry { width: 520, height: 380, scale_120: 120 });
        w.pump();
        let t0 = now_ms();
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        w.run_for(1300);
        unsafe { libc::kill(pid, libc::SIGCONT) };
        w.run_for(1500);
        let resized = panels(&w);
        let failed = w.failed_since(from).map(|(t, reason)| json!({"ms_after_resize": t - t0, "reason": reason}));
        report(
            "recheck_paused_host",
            json!({"[tab a (shown), tab b (hidden, same host)]": {"paused_1300ms_idle": idle, "paused_1300ms_during_resize": resized},
                   "host_failed": failed, "host_alive_after": alive(pid), "load": load_avg()}),
        );
        assert_eq!(idle, json!(["None", "None"]), "the idle pause alone ended the host");
        assert_eq!(resized, json!(["None", "None"]), "a 1.3 s pause during a resize ended the host and all its tabs");
    }

    /// How long the real helper takes to answer a size change while it starts other tabs (an
    /// honest host that is busy): 8 tabs opened in one refresh, then 6 size changes 150 ms
    /// apart. Reports the helper's own answer times; fails only if the host was faulted.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn recheck_size_answers_while_the_host_opens_tabs() {
        let mut w = Wk::new(Opts::test());
        let (a, _) = w.open_shown(&url("a", "/color?c=00ff00"));
        w.until(10.0, "first size answer", |w| w.shell.tab(a).unwrap().layer_size);
        let from = w.events.len();
        let mut waits = vec![];
        for round in 0..6u32 {
            if round == 1 {
                for i in 0..8 {
                    w.shell
                        .open_tab(w.slot.clone(), &url("b", &format!("/input?bg={i}")), NavCause::User, false)
                        .unwrap();
                }
            }
            let geometry = Geometry { width: 400 + round * 16, height: 300 + round * 8, scale_120: 120 };
            let asked = now_ms();
            w.c.resize(geometry);
            let want = geometry.content();
            let got = w.try_until(3.0, |w| {
                w.shell
                    .tab(a)?
                    .layer_size
                    .filter(|s| (s.width, s.height) == (want.width as f64, want.height as f64))
                    .map(|_| now_ms())
            });
            waits.push(got.map(|t| ((t - asked) * 10.0).round() / 10.0));
            w.run_for(150);
        }
        let failed = w.failed_since(from).map(|(_, reason)| reason);
        let host = if failed.is_none() {
            w.op_value(a, json!({"op": "surface_state"}))["answers"].clone()
        } else {
            Value::Null
        };
        let host_ms: Vec<f64> =
            host.as_array().map(|v| v.iter().filter_map(|x| x["ms"].as_f64()).collect()).unwrap_or_default();
        report(
            "recheck_answers_while_busy",
            json!({"asked_to_confirmed_ms": waits, "host_answer_ms_max": host_ms.iter().cloned().fold(0.0, f64::max),
                   "host_answers": host_ms.len(), "host_failed": failed, "load": load_avg()}),
        );
        assert!(failed.is_none(), "the host was faulted: {failed:?}");
    }

    /// §17a.1 item 1 (fix round 2): the real helper stopped (SIGSTOP) with a size change in
    /// flight, its heartbeat stopped with it. 3 s: the shell resends the config, both tabs
    /// and the host stay, the new size shows once the helper runs again and the hidden tab is
    /// shown at that size at once. 6 s: a host stopped as a whole fails on its heartbeat
    /// (`host_unresponsive`), never on the size bound (that one only ever ends the shown tab:
    /// fake host, `a_size_change_the_host_never_answers_ends_that_tab_only_after_seconds`).
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn a_host_stopped_during_a_resize_costs_at_most_its_shown_tab() {
        let mut rows = vec![];
        for (pause_ms, width) in [(3000u64, 520u32), (6000, 540)] {
            let mut w = Wk::new(Opts::test());
            let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
            let (a, _) = w.open_shown(&url("a", "/color?c=00ff00"));
            w.until(10.0, "first size answer", |w| w.shell.tab(a).unwrap().layer_size);
            let pid = w.host_pid(a);
            let from = w.events.len();
            let geometry = Geometry { width, height: 380, scale_120: 120 };
            let want = geometry.content();
            // Stopped first, so the size change is certainly in flight while it is stopped.
            unsafe { libc::kill(pid, libc::SIGSTOP) };
            let t0 = now_ms();
            w.c.resize(geometry);
            w.run_for(pause_ms);
            unsafe { libc::kill(pid, libc::SIGCONT) };
            let shown = w.try_until(3.0, |w| {
                w.shell
                    .tab(a)?
                    .layer_size
                    .filter(|s| (s.width, s.height) == (want.width as f64, want.height as f64))
                    .map(|_| now_ms())
            });
            w.run_for(500);
            let panel_a = format!("{:?}", w.shell.tab(a).unwrap().panel);
            let tab_fault = w.c.stats().tab_faults.iter().any(|(_, r)| r == "layer_config_timeout");
            let failed = w.failed_since(from);
            let mut b_shown = Value::Null;
            if failed.is_none() {
                w.c.select(&mut w.shell, b);
                let t = now_ms();
                b_shown = json!(w
                    .try_until(5.0, |w| w
                        .shell
                        .tab(b)?
                        .layer_size
                        .filter(|s| (s.width, s.height) == (want.width as f64, want.height as f64))
                        .map(|_| now_ms()))
                    .map(|at| ((at - t) * 10.0).round() / 10.0));
            }
            rows.push(json!({"paused_ms": pause_ms, "resends": w.c.config_resends(),
                             "confirmed_ms_after_resize": shown.map(|t| ((t - t0) * 10.0).round() / 10.0),
                             "tab_a_shown": panel_a, "tab_fault": tab_fault, "tab_b_hidden_same_host": format!("{:?}", w.shell.tab(b).unwrap().panel),
                             "host_failed": failed.map(|(t, r)| json!({"ms_after_resize": t - t0, "reason": r})), "host_alive": alive(pid),
                             "b_shown_at_new_size_ms": b_shown, "load": load_avg()}));
        }
        report("host_stopped_during_resize", json!({"rows": rows}));
        let (short, long) = (&rows[0], &rows[1]);
        assert_eq!(short["tab_a_shown"], json!("None"), "{rows:#?}");
        assert!(short["confirmed_ms_after_resize"].is_number() && short["resends"].as_u64() >= Some(2), "{rows:#?}");
        assert_eq!(short["host_failed"], Value::Null, "{rows:#?}");
        assert_eq!(short["tab_b_hidden_same_host"], json!("None"), "{rows:#?}");
        assert!(short["b_shown_at_new_size_ms"].is_number(), "{rows:#?}");
        assert_eq!(long["host_failed"]["reason"], json!("host_unresponsive"), "{rows:#?}");
        assert_eq!(long["tab_fault"], json!(false), "{rows:#?}");
    }

    // ---- the recheck 2 probes (m2-remote-layer-input-recheck2), kept as tests (fix round 3) ----

    /// Recheck 2 finding 1 with the real helper: the window edge dragged steadily, a new
    /// size every `every`-th refresh (16 ms apart), for 10 s. The helper answers every size
    /// once WebKit presented at it. Expected: the tab stays. One row per rate.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn r_recheck2_a_steady_window_drag_with_the_real_helper() {
        let mut rows = vec![];
        for every in [1u32, 2, 4] {
            let mut w = Wk::new(Opts::test());
            let (b, _) = w.open_shown(&url("b", "/input?tab=b"));
            let (a, _) = w.open_shown(&url("a", "/color?c=00ff00"));
            w.until(10.0, "first size answer", |w| w.shell.tab(a).unwrap().layer_size);
            let pid = w.host_pid(a);
            let from = w.events.len();
            let t0 = now_ms();
            let (mut n, mut sent, mut answers, mut last_seq, mut ended) = (0u32, 0u32, 0u32, None, None);
            while now_ms() - t0 < 10_000.0 {
                if n % every == 0 {
                    let k = sent % 400;
                    let width = 480 + if k < 200 { k } else { 400 - k };
                    w.c.resize(Geometry { width, height: 380, scale_120: 120 });
                    sent += 1;
                }
                w.step();
                n += 1;
                let tab = w.shell.tab(a).unwrap();
                if let Some(size) = tab.layer_size {
                    if Some(size.config_seq) != last_seq {
                        last_seq = Some(size.config_seq);
                        answers += 1;
                    }
                }
                if tab.panel.is_some() {
                    ended = Some(((now_ms() - t0) / 100.0).round() / 10.0);
                    break;
                }
                std::thread::sleep(Duration::from_millis(16));
            }
            w.run_for(300);
            let panel_a = format!("{:?}", w.shell.tab(a).unwrap().panel);
            let failed = w.failed_since(from);
            // What the fault leaves: the helper and its other tab; a reload binds A again.
            let mut after = json!(null);
            if ended.is_some() && failed.is_none() {
                let old = w.shell.tab(a).unwrap().binding.is_some();
                w.shell.reload(a, NavCause::User).unwrap();
                let back = w.try_until(10.0, |w| {
                    let t = w.shell.tab(a)?;
                    (t.panel.is_none() && t.layer_size.is_some()).then_some(())
                });
                w.c.select(&mut w.shell, b);
                let b_live = w.try_until(5.0, |w| w.shell.tab(b)?.layer_size.map(|_| ()));
                after = json!({"bound_while_faulted": old, "a_back_after_reload": back.is_some(), "b_shown": b_live.is_some(),
                               "b_panel": format!("{:?}", w.shell.tab(b).unwrap().panel)});
            }
            rows.push(json!({"size_change_every_refreshes": every, "sizes_sent": sent, "answers_seen": answers,
                             "tab_ended_after_s": ended, "tab_a": panel_a, "resends": w.c.config_resends(),
                             "host_failed": failed.map(|(_, r)| r), "host_alive": alive(pid), "after": after, "load": load_avg()}));
        }
        report("r_recheck2_steady_drag", json!({"rows": rows}));
        for row in &rows {
            assert_eq!(
                row["tab_a"],
                json!("None"),
                "a helper that answered {} sizes lost its tab: {rows:#?}",
                row["answers_seen"]
            );
        }
    }

    /// The hands-on test of 12 Dec: the field at the top of a page was "no longer visible" after
    /// the address was entered again (the history shows only that page's own address, three
    /// visits). Entering the same address must not keep the scroll position, which would leave
    /// a field at the top out of view. It does not: that is not what happened then.
    #[test]
    #[ignore = "needs AXIO_WK_BUILD (macOS)"]
    fn same_address_again_and_the_scroll_position() {
        let mut w = Wk::new(Opts::test());
        let page = url("a", "/tall");
        let (a, _) = w.open_shown(&page);
        w.op_value(a, json!({"op": "eval", "js": "scrollTo(0,900);1"}));
        let before = w.value(a, "scrollY").as_f64().unwrap_or(-1.0);
        let from = w.events.len();
        w.shell.navigate(a, &page, NavCause::User).unwrap();
        w.until(20.0, "same address shown", |w| w.uncovered_since(a, from));
        w.run_for(500);
        let after = w.value(a, "scrollY").as_f64().unwrap_or(-1.0);
        let field_top =
            w.value(a, "document.getElementById('t').getBoundingClientRect().top").as_f64().unwrap_or(f64::NAN);
        eprintln!(
            "WKM1 {}",
            json!({"test": "same_address_scroll", "result": {"before": before, "after": after, "field_top_in_view": field_top}})
        );
        assert!(before > 800.0, "the page did not scroll: {before}");
        // Measured 12 Dec: the same address again starts at the top (900 → 0), the field in view.
        assert!(after < 1.0 && (0.0..320.0).contains(&field_top), "the field stays out of view: {after} {field_top}");
    }
}
