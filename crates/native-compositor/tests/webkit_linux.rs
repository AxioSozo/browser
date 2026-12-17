//! The Linux WebKit host (`native/webkit-host/linux-v2`, `axio_wpe_host`, WPE WebKit) under
//! the shell's supervisor and this compositor, headless: the host speaks `axio-control/1`,
//! presents frames over engine-surface-v2 (a udmabuf dma-buf where /dev/udmabuf can be
//! opened, a sealed memfd otherwise), and the software compositor reads every frame back.
//! Pages come only from the local test server (`native/webkit-host/linux-v2/tests/server.py`,
//! loopback, names under `.localhost`). Each test prints its numbers as `WPEM1 {json}`
//! lines on stderr.
//!
//!   native/webkit-host/linux-v2/build.sh OUT ID
//!   AXIO_WPE_BUILD=OUT AXIO_WPE_BUILD_ID=ID cargo test -p native-compositor --test webkit_linux \
//!       -- --ignored --test-threads=1 --nocapture
//!
//! `AXIO_WPE_SHM=1` forces the shm path in the test build (`AXIO_TEST_FORCE_SHM`, honoured only
//! by a build with test hooks).
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use native_compositor::headless::SoftHeadless;
use native_compositor::scene::{is_cover, Geometry};
use native_compositor::{Compositor, Config};
use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::Presentation;
use native_engine::supervisor::write_pin;
use native_engine::{Command, HostSpec, SlotKey, SupervisorConfig};
use native_shell::{NavCause, Panel, Shell, ShellConfig, ShellEvent, TabId};
use serde_json::{json, Value};

/// The window: 480x360 unless `AXIO_WPE_GEOMETRY=WxH` says otherwise (e.g. 1920x1120 for a
/// content area of 1920x1080 under the shell's chrome).
fn geometry() -> Geometry {
    std::env::var("AXIO_WPE_GEOMETRY")
        .ok()
        .and_then(|v| v.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))))
        .map_or(Geometry { width: 480, height: 360, scale_120: 120 }, |(width, height)| Geometry {
            width,
            height,
            scale_120: 120,
        })
}

/// CLOCK_MONOTONIC in ms: the host's clock too (`nowMs` in host.cpp).
fn now_ms() -> f64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: plain clock read into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
}

fn report(what: &str, value: Value) {
    eprintln!("WPEM1 {}", json!({"test": what, "path": path_name(), "result": value}));
}

fn force_shm() -> bool {
    std::env::var("AXIO_WPE_SHM").is_ok_and(|v| !v.is_empty() && v != "0")
}

fn path_name() -> &'static str {
    if force_shm() {
        "shm (forced)"
    } else {
        "default (dmabuf where /dev/udmabuf opens)"
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn scratch(what: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("axio-wpe-{}-{what}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

fn build_dir() -> PathBuf {
    PathBuf::from(std::env::var("AXIO_WPE_BUILD").expect("AXIO_WPE_BUILD: the output folder of build.sh"))
}

fn build_id(variant: &str) -> String {
    let base = std::env::var("AXIO_WPE_BUILD_ID").unwrap_or_else(|_| "webkit-linux-dev".into());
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
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/webkit-host/linux-v2/tests/server.py");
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

#[derive(Clone, Debug)]
struct Opts {
    build: &'static str,
    variant: Variant,
    confine: bool,
    require_sandbox: bool,
    allow_test: bool,
    shm: bool,
    /// More variables in the pin, and more arguments (after the usual ones).
    env: Vec<(&'static str, String)>,
    args: Vec<&'static str>,
}

impl Opts {
    fn test() -> Opts {
        Opts {
            build: "test",
            variant: Variant::Test,
            confine: true,
            require_sandbox: true,
            allow_test: true,
            shm: force_shm(),
            env: vec![],
            args: vec![],
        }
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // in the diagnostics
struct Frame {
    t: f64,
    selected: Option<TabId>,
    covered: bool,
    address: String,
    /// The shell's committed generation of the selected tab at this refresh.
    committed: u64,
    /// The generation of the content frame in the scene.
    content_gen: Option<u64>,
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
    // A zombie is gone for this purpose; signal 0 alone would count it.
    pid > 0
        && fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit_once(')').map(|(_, rest)| !rest.trim_start().starts_with('Z')))
            .unwrap_or(false)
}

/// Proportional set size of `pid` in KiB (`/proc/PID/smaps_rollup`).
fn pss_kib(pid: i32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    text.lines().find_map(|l| l.strip_prefix("Pss:")).and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

impl Wk {
    fn new(opts: Opts) -> Wk {
        let dir = scratch("wk");
        let test_dir = dir.join("results");
        fs::create_dir_all(&test_dir).unwrap();
        let content = geometry().content();
        let mut args: Vec<String> = vec![
            "--profile".into(),
            "{profile}".into(),
            "--view".into(),
            content.width.to_string(),
            content.height.to_string(),
        ];
        if opts.build == "test" {
            args.extend(["--test-dir".into(), test_dir.display().to_string()]);
            if !opts.confine {
                args.push("--no-confine".into());
            }
        }
        args.extend(opts.args.iter().map(|a| a.to_string()));
        let arguments: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut env: Vec<(&str, &str)> = if opts.shm { vec![("AXIO_TEST_FORCE_SHM", "1")] } else { vec![] };
        if std::env::var("AXIO_WPE_TRACE").is_ok() && opts.build == "test" {
            env.push(("AXIO_TEST_TRACE_CONTROL", "1"));
        }
        env.extend(opts.env.iter().map(|(k, v)| (*k, v.as_str())));
        let pin = dir.join("pin.json");
        write_pin(
            &pin,
            "webkit",
            opts.variant,
            &build_id(opts.build),
            &[build_dir().join(opts.build)],
            (0, "axio_wpe_host"),
            &arguments,
            &env,
            &ProfileFiles { remove: vec![], write: Default::default() },
        )
        .unwrap();
        let log = dir.join("host.log");
        let config = ShellConfig {
            supervisor: SupervisorConfig {
                hello_deadline: Duration::from_secs(10),
                allow_test_hosts: opts.allow_test,
                surface_channels: true,
                // As the product shell (the defaults): a cgroup and the launcher's namespaces
                // (bubblewrap, WPE's web process sandbox, still works in them) or no host.
                // AXIO_DEV_TREE=fallback (a debug build: the development policies): the
                // fallback and no confinement where they cannot be had.
                ..if std::env::var("AXIO_DEV_TREE").is_ok_and(|v| v == "fallback") {
                    SupervisorConfig {
                        tree: native_engine::TreePolicy::Cgroup,
                        confine: native_engine::Confine::NamespacesOrOff,
                        ..SupervisorConfig::default()
                    }
                } else {
                    SupervisorConfig::default()
                }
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
                presentation: Presentation::Frames,
                log: Some(log.clone()),
            },
        );
        let backend = SoftHeadless::new(&geometry());
        let c = Compositor::new(Box::new(backend), Config { geometry: geometry(), ..Config::default() }, &mut shell);
        Wk { shell, c, slot, dir, test_dir, log, events: vec![], frames: vec![], rid: 0 }
    }

    fn step(&mut self) {
        let events = self.c.frame(&mut self.shell);
        let t = now_ms();
        for e in events {
            self.events.push((t, e));
        }
        let r = self.c.last_report().cloned().unwrap_or_default();
        let (center, cover_pixel) = match self.c.readback() {
            Some(image) => {
                let content = geometry().content();
                let px = image.at(
                    geometry().physical(content.x + content.width / 2),
                    geometry().physical(content.y + content.height / 2),
                );
                (px, is_cover(px))
            }
            None => (0, false),
        };
        let committed = r.selected.and_then(|s| self.shell.tab(s)).map_or(0, |t| t.nav.host_generation());
        self.frames.push(Frame {
            t,
            selected: r.selected,
            covered: r.covered,
            address: r.address,
            committed,
            content_gen: r.content.map(|c| c.2 .0),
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

    /// For the tests whose page starts content processes as fast as it navigates (r7 to r9):
    /// wait (up to 60 s, the shell kept running) until the machine is quiet again (runnable
    /// processes at most the CPU count, five samples in a row, from `/proc/loadavg`; the load
    /// average itself lags by minutes), then open with a 60 s budget. What is measured is
    /// what happens after the open, not how a starved machine starts a tab.
    fn open_shown_when_quiet(&mut self, url: &str) -> (TabId, f64) {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let running = || -> usize {
            fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|l| l.split_whitespace().nth(3).and_then(|rt| rt.split('/').next()?.parse().ok()))
                .unwrap_or(0)
        };
        let t0 = now_ms();
        let mut calm = 0;
        while calm < 5 && now_ms() - t0 < 60_000.0 {
            calm = if running() <= cpus { calm + 1 } else { 0 };
            self.run_for(200);
        }
        let from = self.events.len();
        let t0 = now_ms();
        let tab = self.open(url);
        let t = self.until(60.0, "first uncover", |w| w.uncovered_since(tab, from));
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

    /// The `value` of an `eval` answer: a JSON text of a one-element array.
    fn op_value(&mut self, tab: TabId, op: Value) -> Value {
        let answer = self.op(tab, op);
        let text = answer["value"].as_str().unwrap_or("[null]").to_owned();
        serde_json::from_str::<Value>(&text).ok().and_then(|v| v.get(0).cloned()).unwrap_or(Value::Null)
    }

    /// The host and every process under it: (pid, name).
    fn process_list(&mut self, tab: TabId) -> Vec<(i32, String)> {
        let p = self.op(tab, json!({"op": "processes"}));
        let p = &p["processes"];
        let mut out = vec![(p["host"].as_i64().unwrap_or(0) as i32, "host".to_owned())];
        for c in p["all"].as_array().cloned().unwrap_or_default() {
            out.push((c["pid"].as_i64().unwrap_or(0) as i32, c["name"].as_str().unwrap_or("").to_owned()));
        }
        out.retain(|p| p.0 > 0);
        out
    }

    fn processes(&mut self, tab: TabId) -> Vec<i32> {
        self.process_list(tab).into_iter().map(|p| p.0).collect()
    }

    /// `axio-wpe <kind> target=T gen=G at=MS` lines of the host's log: (target, gen) → at.
    fn host_times(&self, kind: &str) -> BTreeMap<(u64, u64), f64> {
        let mut out = BTreeMap::new();
        let prefix = format!("axio-wpe {kind} ");
        for line in fs::read_to_string(&self.log).unwrap_or_default().lines() {
            let Some(rest) = line.strip_prefix(&prefix) else { continue };
            let field = |name: &str| rest.split(' ').find_map(|kv| kv.strip_prefix(name)).unwrap_or("");
            let gen = field("doc=").parse().or_else(|_| field("gen=").parse());
            if let (Ok(target), Ok(gen), Ok(at)) = (field("target=").parse(), gen, field("at=").parse()) {
                out.insert((target, gen), at);
            }
        }
        out
    }

    fn hello_line(&self) -> String {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .rfind(|l| l.starts_with("axio-wpe hello"))
            .unwrap_or("")
            .to_owned()
    }

    /// How many `axio-wpe <kind> ...` lines the host logged.
    fn log_count(&self, kind: &str) -> usize {
        let prefix = format!("axio-wpe {kind} ");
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
        if std::env::var("AXIO_WPE_KEEP").is_err() {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// One navigation, watched from the compositor's side: every refresh is read back, so what the
/// user would have seen under each address is known pixel by pixel. `old`/`new`: the page
/// colours before and after.
#[derive(Debug, Default)]
struct Watched {
    /// From the shell's navigate: the host's commit, its first_paint (host log), the shell's
    /// commit and uncover.
    host_commit_ms: f64,
    host_first_paint_ms: f64,
    commit_ms: f64,
    uncover_ms: f64,
    /// Uncovered refreshes under the new address until the end of the watch: of the new page,
    /// of the old page, of neither, the cover colour.
    new_after: usize,
    old_after: usize,
    other_after: usize,
    blank_after: usize,
    /// Uncovered refreshes whose content frame is of another generation than the committed one.
    gen_mismatch: usize,
}

enum How<'a> {
    Navigate(&'a str),
    Reload,
    Op(Value),
}

impl Wk {
    fn watched(
        &mut self,
        tab: TabId,
        how: How,
        expect_url: Option<&str>,
        new: Option<(u8, u8, u8)>,
        old: Option<(u8, u8, u8)>,
    ) -> Watched {
        let from = self.events.len();
        let frames_from = self.frames.len();
        let gen_before = self.shell.tab(tab).unwrap().nav.host_generation();
        let t0 = now_ms();
        match how {
            How::Navigate(u) => self.shell.navigate(tab, u, NavCause::User).unwrap(),
            How::Reload => self.shell.reload(tab, NavCause::User).unwrap(),
            How::Op(op) => {
                self.send_op(tab, op);
            }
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
        let target = self.target(tab);
        let mut w = Watched { commit_ms: t_commit - t0, uncover_ms: t_uncover - t0, ..Watched::default() };
        w.host_commit_ms = self.host_times("commit").get(&(target, gen)).map_or(f64::NAN, |c| c - t0);
        w.host_first_paint_ms = self.host_times("first_paint").get(&(target, gen)).map_or(f64::NAN, |c| c - t0);
        for f in &self.frames[frames_from..] {
            if f.selected != Some(tab) || f.covered || f.committed != gen {
                continue;
            }
            if f.content_gen.is_some_and(|g| g != gen) {
                w.gen_mismatch += 1;
            }
            let c = rgb(f.center);
            if f.cover_pixel {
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
        w
    }
}

fn stats(mut v: Vec<f64>) -> Value {
    v.retain(|x| x.is_finite());
    v.sort_by(f64::total_cmp);
    let r = |x: Option<&f64>| x.map(|x| (x * 10.0).round() / 10.0);
    json!({"n": v.len(), "min": r(v.first()), "median": r(v.get(v.len() / 2)), "p90": r(v.get(v.len() * 9 / 10)), "max": r(v.last())})
}

fn summary(rows: &[Watched]) -> Value {
    json!({
        "n": rows.len(),
        "host_commit_to_first_paint_ms": stats(rows.iter().map(|w| w.host_first_paint_ms - w.host_commit_ms).collect()),
        "shell_commit_to_uncover_ms": stats(rows.iter().map(|w| w.uncover_ms - w.commit_ms).collect()),
        "navigate_to_uncover_ms": stats(rows.iter().map(|w| w.uncover_ms).collect()),
        "old_after_uncover": rows.iter().map(|w| w.old_after).sum::<usize>(),
        "blank_after_uncover": rows.iter().map(|w| w.blank_after).sum::<usize>(),
        "other_after_uncover": rows.iter().map(|w| w.other_after).sum::<usize>(),
        "new_after_uncover": rows.iter().map(|w| w.new_after).sum::<usize>(),
        "gen_mismatch": rows.iter().map(|w| w.gen_mismatch).sum::<usize>(),
    })
}

fn load_avg() -> String {
    fs::read_to_string("/proc/loadavg").map(|s| s.split(' ').take(3).collect::<Vec<_>>().join(" ")).unwrap_or_default()
}

// ---- the tests ----

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn smoke_sandboxed_host_presents_frames() {
    let mut w = Wk::new(Opts::test());
    let (tab, open_ms) = w.open_shown(&url("a", "/color?c=ff0000"));
    let t = w.shell.tab(tab).unwrap();
    assert_eq!(t.nav.url(), url("a", "/color?c=ff0000"));
    w.run_for(300);
    let center = rgb(w.frames.last().unwrap().center);
    let procs = w.process_list(tab);
    let frames = w.op(tab, json!({"op": "frames"}));
    let s = w.c.stats();
    report(
        "smoke",
        json!({"open_to_uncover_ms": open_ms, "center": format!("{center:?}"), "processes": format!("{procs:?}"), "frames": frames,
               "presents": s.presents, "releases": s.releases, "hello": w.hello_line(), "load": load_avg()}),
    );
    assert!(near(center, hex("ff0000")), "the compositor did not show the page: {center:?}");
    assert!(procs.iter().any(|p| p.1.starts_with("WPEWebProcess")), "{procs:?}");
    assert!(procs.iter().any(|p| p.1 == "bwrap"), "WebKit's bubblewrap sandbox is not in use: {procs:?}");
    assert!(w.c.errors().is_empty(), "{:?}", w.c.errors());
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn navigations_never_show_old_pixels_under_the_new_address() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let pages = [("a", "00ff00"), ("b", "0000ff"), ("b", "ff00ff"), ("c", "ffff00"), ("a", "00ffff"), ("c", "ff0000")];
    let mut rows = vec![];
    let mut old = hex("ff0000");
    let rounds: usize = std::env::var("AXIO_WPE_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    for round in 0..rounds {
        for (host, c) in pages {
            let u = url(host, &format!("/color?c={c}&r={round}"));
            rows.push(w.watched(tab, How::Navigate(&u), Some(&u), Some(hex(c)), Some(old)));
            old = hex(c);
        }
    }
    let s = summary(&rows);
    report("hold", json!({"summary": s, "load": load_avg()}));
    for r in &rows {
        assert_eq!(r.old_after, 0, "old page under the new address: {r:?}");
        assert_eq!(r.gen_mismatch, 0, "{r:?}");
        assert!(r.new_after > 0, "the new page never showed: {r:?}");
    }
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn a_heavy_page_uncovers_on_its_own_pixels() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let mut rows = vec![];
    for i in 0..3 {
        let u = url("b", &format!("/late?n=400000&i={i}"));
        rows.push(w.watched(tab, How::Navigate(&u), Some(&u), Some(hex("0000ff")), Some(hex("ff0000"))));
        let back = url("a", &format!("/color?c=ff0000&i={i}"));
        w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("ff0000")), Some(hex("0000ff")));
    }
    report("heavy", summary(&rows));
    for r in &rows {
        assert_eq!(r.old_after, 0, "{r:?}");
    }
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn p1_reload_and_history_each_get_their_own_first_paint() {
    let mut w = Wk::new(Opts::test());
    let red = url("a", "/color?c=ff0000");
    let (tab, _) = w.open_shown(&red);
    let mut reload = vec![];
    for i in 0..3 {
        reload.push(w.watched(tab, How::Reload, Some(&red), Some(hex("ff0000")), None));
        let g = url("b", &format!("/color?c=00ff00&i={i}"));
        reload.push(w.watched(tab, How::Navigate(&g), Some(&g), Some(hex("00ff00")), Some(hex("ff0000"))));
        reload.push(w.watched(tab, How::Navigate(&red), Some(&red), Some(hex("ff0000")), Some(hex("00ff00"))));
    }
    let blue = url("b", "/color?c=0000ff");
    w.watched(tab, How::Navigate(&blue), Some(&blue), Some(hex("0000ff")), Some(hex("ff0000")));
    let mut history = vec![];
    for _ in 0..3 {
        history.push(w.watched(
            tab,
            How::Op(json!({"op": "history", "how": "back"})),
            Some(&red),
            Some(hex("ff0000")),
            Some(hex("0000ff")),
        ));
        history.push(w.watched(
            tab,
            How::Op(json!({"op": "history", "how": "forward"})),
            Some(&blue),
            Some(hex("0000ff")),
            Some(hex("ff0000")),
        ));
    }
    report("p1_reload_history", json!({"reload": summary(&reload), "history": summary(&history)}));
    for r in reload.iter().chain(&history) {
        assert_eq!(r.old_after, 0, "{r:?}");
    }
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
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
        let g = url("b", &format!("/color?c=00ff00&i={i}"));
        let ok = w.watched(tab, How::Navigate(&g), Some(&g), Some(hex("00ff00")), Some(hex("ff0000")));
        assert_eq!(ok.old_after, 0);
        w.watched(tab, How::Navigate(&red), Some(&red), Some(hex("ff0000")), Some(hex("00ff00")));
    }
    report("p1_error", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn p5_a_page_that_reloads_itself_or_goes_back() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let act = url("b", "/act?do=reload&ms=300&c=8080ff");
    let first = w.watched(tab, How::Navigate(&act), Some(&act), Some(hex("8080ff")), Some(hex("ff0000")));
    let mut reloads = vec![first];
    for _ in 0..2 {
        reloads.push(w.watched(tab, How::Op(json!({"op": "processes"})), Some(&act), Some(hex("8080ff")), None));
    }
    let green = url("a", "/color?c=00ff00");
    w.watched(tab, How::Navigate(&green), Some(&green), Some(hex("00ff00")), Some(hex("8080ff")));
    let back = url("b", "/act?do=back&ms=1500&c=8080ff");
    w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("8080ff")), Some(hex("00ff00")));
    let went_back =
        w.watched(tab, How::Op(json!({"op": "processes"})), Some(&green), Some(hex("00ff00")), Some(hex("8080ff")));
    report("p5", json!({"page_reload": summary(&reloads), "page_back": summary(std::slice::from_ref(&went_back))}));
    for r in reloads.iter().chain([&went_back]) {
        assert_eq!(r.old_after, 0, "{r:?}");
    }
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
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
            w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("ff0000")), None);
            runs.push(w.watched(tab, How::Navigate(u), Some(u), Some(*colour), Some(hex("ff0000"))));
        }
        rows.insert(*name, summary(&runs));
    }
    report("p6", json!(rows));
    for (name, row) in &rows {
        assert_eq!(row["old_after_uncover"], json!(0), "{name}: {row}");
    }
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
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
        w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("ff0000")), None);
        let r = w.watched(tab, How::Navigate(&u), Some(&u), Some(hex("00ff00")), Some(hex("ff0000")));
        rows.insert(name, summary(std::slice::from_ref(&r)));
        assert_eq!(r.old_after, 0, "{name}: {r:?}");
    }
    report("p7_slow_frame", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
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
                w.watched(tab, How::Navigate(&back), Some(&back), Some(hex("ff0000")), None);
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
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn p7_addresses_over_the_limit_end_only_their_tab() {
    let mut w = Wk::new(Opts::test());
    let mut rows = BTreeMap::new();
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
        let state = json!({"fault": fault.as_ref().map(|f| f.1.clone()), "fault_ms": fault.as_ref().map(|f| f.0 - t0),
               "host_alive": host_ok, "panel": format!("{:?}", t.panel), "url_len": t.nav.url().len(),
               "failure": format!("{:?}", t.nav.failure().map(|f| f.kind)), "pending": t.nav.pending().is_some()});
        rows.insert(name, state);
        assert!(host_ok, "the host ended for one tab's address ({name})");
        // A redirect over the limit is refused by the host and ends the shell's navigation
        // as a failure (the page never had that address); a page's own navigation or push
        // ends its tab.
        if name == "redirect" {
            let t = w.shell.tab(tab).unwrap();
            assert!(
                fault.is_some() || (t.nav.pending().is_none() && t.nav.url().len() <= 8192),
                "{name}: {}",
                rows[name]
            );
        } else {
            assert_eq!(fault.map(|f| f.1), Some("url_too_long".to_owned()), "{name}");
        }
        w.shell.close_tab(tab);
    }
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let exact = url("a", "/longgo?n=8192");
    let from = w.events.len();
    w.shell.navigate(tab, &exact, NavCause::User).unwrap();
    let ok = w.try_until(10.0, |w| {
        let t = w.shell.tab(tab).unwrap();
        (t.nav.url().len() == 8192 && w.uncovered_since(tab, from).is_some()).then_some(())
    });
    rows.insert("exactly_8192", json!({"uncovered": ok.is_some(), "fault": w.fault_since(tab, from).map(|f| f.1)}));
    let long = format!("{}{}", url("a", "/color?c=00ff00&pad="), "p".repeat(9000));
    let from = w.events.len();
    let sent = w.shell.navigate(tab, &long, NavCause::User);
    w.run_for(1000);
    rows.insert(
        "shell_navigate_9000",
        json!({"navigate": format!("{sent:?}"), "fault": w.fault_since(tab, from).map(|f| f.1), "host_failed": w.failed_since(from).map(|f| f.1),
               "url_len": w.shell.tab(tab).map(|t| t.nav.url().len()), "pending": w.shell.tab(tab).map(|t| t.nav.pending().is_some()),
               "covered": w.shell.tab(tab).map(|t| t.cover.covered())}),
    );
    report("p7_long_address", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn i1_a_dead_or_stalled_host() {
    let mut rows = BTreeMap::new();
    {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let pids = w.processes(tab);
        let from = w.events.len();
        let t0 = now_ms();
        // SAFETY: the test's own host.
        unsafe { libc::kill(w.host_pid(tab), libc::SIGKILL) };
        let (t, reason) = w.until(10.0, "host failure", |w| w.failed_since(from));
        w.until(10.0, "reaped", |w| w.shell.tab(tab).unwrap().binding.is_none().then_some(()));
        // The host's WebKit processes go with it (PR_SET_PDEATHSIG, bwrap --die-with-parent).
        let gone = w.try_until(5.0, |_| pids.iter().all(|p| !alive(*p)).then(now_ms));
        let left: Vec<i32> = pids.iter().copied().filter(|p| alive(*p)).collect();
        w.run_for(300);
        let from2 = w.events.len();
        let t1 = now_ms();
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
            json!({"detect_ms": t - t0, "reason": reason, "children_gone_ms": gone.map(|g| g - t0), "left": left,
                   "reload": format!("{reload:?}"), "reload_to_uncover_ms": back.map(|b| b - t1)}),
        );
        assert!(back.is_some(), "the user's reload did not bring the tab back");
        assert!(left.is_empty(), "WebKit processes outlived a killed host: {left:?}");
    }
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
    {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let from = w.events.len();
        let t0 = now_ms();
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
        rows.insert(
            "content_crash",
            json!({"kill": killed, "panel": format!("{:?}", w.shell.tab(tab).map(|t| t.panel.clone())), "reload": format!("{reload:?}"),
                   "panel_ms": crashed.map(|c| c - t0), "host_failed": w.failed_since(from).map(|f| f.1), "reload_to_uncover_ms": back.map(|b| b - t1)}),
        );
        assert!(crashed.is_some(), "no crash panel");
        assert!(back.is_some(), "the reload after a content crash did not uncover");
    }
    report("i1", json!(rows));
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn hidden_tabs_get_no_frames() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let hidden = w.shell.open_tab(w.slot.clone(), &url("b", "/color?c=00ff00"), NavCause::User, false).unwrap();
    w.until(10.0, "hidden tab commits", |w| (w.shell.tab(hidden).unwrap().nav.host_generation() >= 1).then_some(()));
    w.run_for(1500);
    let hidden_frames = w.op(hidden, json!({"op": "frames"}));
    let shown_frames = w.op(tab, json!({"op": "frames"}));
    let hidden_presents = w.c.stats().hidden_presents;
    // Selecting it: frames start, the tab uncovers on its own pixels.
    let from = w.events.len();
    w.c.select(&mut w.shell, hidden);
    let t0 = now_ms();
    let shown = w.until(10.0, "selected tab uncovers", |w| w.uncovered_since(hidden, from));
    w.run_for(200);
    let center = rgb(w.frames.last().unwrap().center);
    report(
        "hidden",
        json!({"hidden_frames": hidden_frames, "visible_frames": shown_frames, "hidden_presents": hidden_presents,
               "select_to_uncover_ms": shown - t0, "center_after_select": format!("{center:?}")}),
    );
    assert_eq!(hidden_frames["sent"], json!(0), "a hidden tab sent frames: {hidden_frames}");
    assert!(near(center, hex("00ff00")), "{center:?}");
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn sandbox_the_kernel_verdict_and_webkits_bubblewrap() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let own = w.op(tab, json!({"op": "sandbox"}));
    let procs = w.process_list(tab);
    // The content process sees no home folder of the user and no host file system beyond
    // what WebKit's bubblewrap profile binds; asked from the page's own world.
    let page = w.op_value(tab, json!({"op": "eval", "js": "typeof require + ':' + typeof process"}));
    let status = |pid: i32| -> String {
        fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("Seccomp:") || l.starts_with("NoNewPrivs:"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let web: Vec<(i32, String)> = procs
        .iter()
        .filter(|p| p.1.starts_with("WPEWebProcess") || p.1.starts_with("WPENetworkProce"))
        .map(|p| (p.0, format!("{} {}", p.1, status(p.0))))
        .collect();
    // A process in its own pid namespace (bubblewrap --unshare-pid) has another pid inside.
    let ns =
        |pid: i32| fs::read_link(format!("/proc/{pid}/ns/pid")).map(|p| p.display().to_string()).unwrap_or_default();
    let host_ns = ns(w.host_pid(tab));
    let web_ns: Vec<String> = web.iter().filter(|p| p.1.starts_with("WPEWebProcess")).map(|p| ns(p.0)).collect();
    let network_ns: Vec<String> = web.iter().filter(|p| p.1.starts_with("WPENetworkProce")).map(|p| ns(p.0)).collect();
    report(
        "sandbox",
        json!({"host": own, "webkit": format!("{web:?}"), "host_pid_ns": host_ns, "web_process_pid_ns": web_ns, "network_process_pid_ns": network_ns, "page": page,
               "bwrap": procs.iter().filter(|p| p.1 == "bwrap").count(), "hello": w.hello_line()}),
    );
    assert!(own["status"].as_str().unwrap_or("").contains("Seccomp:\t2"), "{own}");
    assert_eq!(own["ptrace_errno"], json!(1), "ptrace is not denied in the host: {own}");
    assert!(procs.iter().any(|p| p.1 == "bwrap"), "{procs:?}");
    assert!(!web_ns.is_empty(), "no web process");
    assert!(web_ns.iter().all(|n| !n.is_empty() && *n != host_ns), "a web process shares the host's pid namespace");
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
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
    attempt("test_build_product_pin", Opts { variant: Variant::Product, allow_test: false, ..Opts::test() }, None);
    attempt("unconfined_where_required", Opts { confine: false, ..Opts::test() }, None);
    attempt("extra_field", Opts::test(), Some(r#"{"event":"heartbeat","n":99,"ht":1}"#));
    attempt(
        "commit_gen_zero",
        Opts::test(),
        Some(r#"{"event":"commit","target":1,"gen":0,"nav":0,"url":"about:blank","secure_content":false}"#),
    );
    report("security", json!(rows));
    for (name, row) in &rows {
        assert!(row["failed"].is_string(), "{name}: the shell accepted it: {row}");
    }
    // The kill switch of WebKit's sandbox in the host's environment: the host refuses to start.
    let refused = std::process::Command::new(build_dir().join("product/axio_wpe_host"))
        .args(["--profile", "/nonexistent-axio-profile"])
        .env("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.code());
    report("sandbox_kill_switch", json!({"exit": format!("{refused:?}")}));
    assert_eq!(refused.ok().flatten(), Some(70));
}

#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn product_build_serves_sandboxed_without_test_hooks() {
    let mut w = Wk::new(Opts { build: "product", variant: Variant::Product, allow_test: false, ..Opts::test() });
    let (tab, open_ms) = w.open_shown(&url("a", "/color?c=ff0000"));
    let g = url("b", "/color?c=00ff00");
    let from = w.events.len();
    let t0 = now_ms();
    w.shell.navigate(tab, &g, NavCause::User).unwrap();
    let t = w.until(10.0, "second page", |w| w.uncovered_since(tab, from));
    w.run_for(200);
    let center = rgb(w.frames.last().unwrap().center);
    report(
        "product",
        json!({"open_to_uncover_ms": open_ms, "navigate_to_uncover_ms": t - t0, "center": format!("{center:?}"), "hello": w.hello_line()}),
    );
    assert!(near(center, hex("00ff00")), "{center:?}");
}

/// T3 (BRIEF): the last tab of the engine closes, its host and every WebKit process end
/// (zero processes), and a new tab brings it back. Also commit → first_paint of each cold open.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn t3_back_from_zero_processes() {
    let rounds: usize = std::env::var("AXIO_WPE_T3_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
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
        let host_commit = w.host_times("commit").get(&(target, gen)).copied();
        let fp = w.host_times("first_paint").get(&(target, gen)).copied();
        // The host's main() began (its own clock, CLOCK_MONOTONIC like ours).
        let main_at =
            w.hello_line().split(' ').find_map(|kv| kv.strip_prefix("started_at=")).and_then(|v| v.parse::<f64>().ok());
        rows.push(json!({"pids": pids.len(), "asked": asked, "to_zero_ms": zero.map(|z| z - t_close), "left": left, "back_ms": back - t_open,
                         "hello_ms": ready.map(|r| r - t_open), "host_main_ms": main_at.map(|m| m - t_open),
                         "host_commit_ms": host_commit.map(|c| c - t_open),
                         "shell_commit_ms": commit.map(|c| c - t_open), "first_paint_ms": fp.map(|f| f - t_open),
                         "commit_to_first_paint_ms": host_commit.zip(fp).map(|(c, f)| f - c)}));
        assert!(left.is_empty(), "round {i}: processes left after zero: {left:?}");
    }
    let col = |k: &str| rows.iter().filter_map(|r| r[k].as_f64()).collect::<Vec<_>>();
    report(
        "t3",
        json!({"cold_open_ms": cold, "rounds": rows, "back_ms": stats(col("back_ms")), "to_zero_ms": stats(col("to_zero_ms")),
               "hello_ms": stats(col("hello_ms")), "host_main_ms": stats(col("host_main_ms")), "commit_to_first_paint_ms": stats(col("commit_to_first_paint_ms")),
               "sandbox": "bubblewrap (WebKit) + seccomp deny list (host), kernel verdict required", "load": load_avg()}),
    );
}

/// Idle footprint: PSS of the host and every process under it, one tab on a small page,
/// after 10 s of idle; then with the tab hidden.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn idle_footprint() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let idle: u64 = std::env::var("AXIO_WPE_IDLE_S").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    w.run_for(idle * 1000);
    let measure = |w: &mut Wk| {
        if let Some((_, reason)) = w.failed_since(0) {
            report("idle_footprint_failed", json!({"geometry": format!("{:?}", geometry()), "host_failed": reason}));
            panic!("the host failed: {reason}\n{}", w.diagnostics());
        }
        let procs = w.process_list(tab);
        let rows: Vec<Value> =
            procs.iter().map(|(pid, name)| json!({"pid": pid, "name": name, "pss_kib": pss_kib(*pid)})).collect();
        let total: u64 = procs.iter().filter_map(|p| pss_kib(p.0)).sum();
        let unreadable = procs.iter().filter(|p| pss_kib(p.0).is_none()).count();
        json!({"total_pss_mib": (total as f64 / 1024.0 * 10.0).round() / 10.0, "unreadable": unreadable, "processes": rows})
    };
    let visible = measure(&mut w);
    // The tab in the background (another tab selected).
    let other = w.shell.open_tab(w.slot.clone(), "about:blank", NavCause::User, true).unwrap();
    w.c.select(&mut w.shell, other);
    w.run_for(idle * 1000);
    let two_tabs = measure(&mut w);
    report(
        "idle_footprint",
        json!({"idle_s": idle, "content": format!("{}x{}", geometry().content().width, geometry().content().height),
               "one_tab": visible, "two_tabs_one_hidden": two_tabs, "load": load_avg()}),
    );
}

// ---- The M1 security review's probes (as in the macOS suite, `tests/webkit.rs`). ----

fn review_rounds(default: usize) -> usize {
    std::env::var("AXIO_WPE_RV_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn origin_of(address: &str) -> String {
    native_shell::origin::parse(address).map(|a| a.origin).unwrap_or_default()
}

/// Finding 1 (I3, I5): a page's own commit after the user's navigation keeps its own address,
/// and a prompt it raises is asked under its own origin.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn f1_a_page_commit_after_the_users_navigation_keeps_its_own_address() {
    let rounds = review_rounds(4);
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

/// Finding 2: a page renaming itself (`history.replaceState`) while the user navigates away.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn f2_a_renaming_page_and_a_typed_navigation() {
    let rounds = review_rounds(4);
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

/// Finding 3: the last tab closes, `stop_idle_hosts`, and a tab opens at once.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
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
        let shown = w.try_until(20.0, |w| w.uncovered_since(opened, from));
        rows.push(json!({"asked": asked, "first_open": first, "waited_for_the_reap": waited,
                         "uncovered_after_ms": shown.map(|s| ((s - t0) * 10.0).round() / 10.0),
                         "old_host_alive_at_the_end": alive(pid), "new_host": w.host_pid(opened) != pid}));
        assert!(shown.is_some(), "round {i}: {}", w.diagnostics());
        assert!(!alive(pid) && w.host_pid(opened) != pid, "round {i}: {rows:?}");
        tab = opened;
    }
    report("f3_stop_idle_then_open", json!({"rows": rows, "load": load_avg()}));
}

/// Finding 4: a typed navigation beats a page that keeps navigating.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn f4_a_typed_navigation_beats_a_page_that_keeps_navigating() {
    let rounds = review_rounds(6);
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
            let t_nav = now_ms();
            w.shell.navigate(tab, &typed, NavCause::User).unwrap();
            let arrived = w.try_until(8.0, |w| {
                let t = w.shell.tab(tab)?;
                (t.nav.url() == typed && !t.cover.covered()).then(|| now_ms() - t_nav)
            });
            let page = if arrived.is_some() {
                w.op_value(tab, json!({"op": "eval", "js": "location.href"})).as_str().unwrap_or("").to_owned()
            } else {
                String::new()
            };
            let row = json!({"every_ms": every, "round": i, "typed_loaded_ms": arrived.map(f64::round),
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
        summary.push(json!({"every_ms": every, "runs": rows.len(), "typed_loaded": loaded,
                            "typed_loaded_ms": stats(rows.iter().filter_map(|r| r["typed_loaded_ms"].as_f64()).collect()),
                            "page_loads_refused": w.log_count("page_nav_refused").saturating_sub(refused_before)}));
        all.extend(rows);
    }
    report("f4_page_that_keeps_navigating", json!({"summary": summary, "rows": all, "load": load_avg()}));
    for s in &summary {
        assert_eq!(s["typed_loaded"], s["runs"], "{s}");
    }
}

/// Finding 4, the other side: a page's own navigation goes once the user's has committed.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn f4_page_navigations_go_when_the_shell_has_none_pending() {
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let typed = url("b", "/go?to=/color%3Fc%3D00ff00&ms=100");
    let from = w.events.len();
    w.shell.navigate(tab, &typed, NavCause::User).unwrap();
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

/// A typed fragment navigation is a same-document change: it must end, and the page may
/// navigate itself again.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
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

/// A page built to win (a link's `click()` or `window.stop()` every 1 ms): the tab ends
/// honestly within 10 s.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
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

// ---- Fix round 1 of the M1 security review (docs/native/reviews/m1-webkit-linux-security.md,
// probes rv1–rv9): each reviewer probe as a test that holds. ----

fn rounds_env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

impl Wk {
    fn url_of(&self, tab: TabId) -> String {
        self.shell.tab(tab).map(|t| t.nav.url().to_owned()).unwrap_or_default()
    }

    /// Goes to `u` by the address bar: true when it is shown (uncovered under `u`) within `secs`.
    fn goto_within(&mut self, tab: TabId, u: &str, secs: f64) -> bool {
        let from = self.events.len();
        if self.shell.navigate(tab, u, NavCause::User).is_err() {
            return false;
        }
        self.try_until(secs, |w| (w.url_of(tab) == u && w.uncovered_since(tab, from).is_some()).then_some(())).is_some()
    }

    /// The host log lines written since line `from`.
    fn log_since(&self, from: usize) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .skip(from)
            .map(|l| l.chars().take(220).collect())
            .collect()
    }

    fn log_lines(&self) -> usize {
        fs::read_to_string(&self.log).unwrap_or_default().lines().count()
    }
}

/// Review finding 1 (rv4): a static page whose only paint reached the host before its commit
/// did (most often while the host's main loop is busy for a moment) still uncovers: the host
/// asks WebKit for a frame when the fence ends with nothing new to stamp. `AXIO_WPE_R1_LOADS`
/// loads (default 120), every case in turn; none may stay covered for 5 s.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r1_a_page_that_paints_once_always_uncovers() {
    let loads = rounds_env("AXIO_WPE_R1_LOADS", 120);
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let cases: [(&str, &str, u64, u64); 9] = [
        ("early_script", "/early?how=script", 0, 0),
        ("early_script_push", "/early?how=script&push=1", 0, 0),
        ("static_no_script", "/rv-slow?c=c0ffee", 0, 0),
        ("early_script_host_busy", "/early?how=script", 120, 0),
        ("early_script_host_busy_10", "/early?how=script", 120, 10),
        ("early_script_host_busy_25", "/early?how=script", 120, 25),
        ("static_host_busy", "/rv-slow?c=c0ffee", 120, 0),
        ("static_host_busy_10", "/rv-slow?c=c0ffee", 120, 10),
        ("static_host_busy_25", "/rv-slow?c=c0ffee", 120, 25),
    ];
    let mut ms = vec![];
    let mut misses = vec![];
    let nudges_before = w.log_count("nudge");
    for i in 0..loads {
        let (name, path, stall, delay) = cases[i % cases.len()];
        let back = url("a", &format!("/color?c=ff0000&q={name}{i}"));
        if !w.goto_within(tab, &back, 6.0) {
            misses.push(json!({"case": "back", "round": i, "state": w.state(tab)}));
            w.goto_within(tab, &url("c", &format!("/color?c=0000ff&unstick={i}")), 6.0);
        }
        w.run_for(150);
        let u = url(if i % 2 == 0 { "a" } else { "b" }, &format!("{path}&i={i}"));
        let from = w.events.len();
        let lines = w.log_lines();
        w.shell.navigate(tab, &u, NavCause::User).unwrap();
        if stall > 0 {
            w.run_for(delay);
            w.send_op(tab, json!({"op": "stall", "ms": stall}));
        }
        let commit = w.try_until(10.0, |w| w.committed_since(tab, from));
        let shown = w.try_until(5.0, |w| w.uncovered_since(tab, from));
        match (commit, shown) {
            (Some(c), Some(t)) => ms.push(t - c.0),
            _ => misses.push(json!({"case": name, "round": i, "committed": commit.is_some(), "state": w.state(tab),
                                    "host_log_of_this_load": w.log_since(lines)})),
        }
    }
    report(
        "r1_paints_once",
        json!({"loads": loads, "stuck": misses.len(), "commit_to_uncover_ms": stats(ms),
               "nudges": w.log_count("nudge") - nudges_before, "misses": misses, "load": load_avg()}),
    );
    assert!(misses.is_empty(), "{} of {loads} loads stayed covered: {misses:?}", misses.len());
}

impl Wk {
    /// Plain refreshes (no per-refresh record) for `ms`.
    fn pump_plain(&mut self, ms: u64) {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            let t = now_ms();
            for e in self.c.frame(&mut self.shell) {
                self.events.push((t, e));
            }
            self.c.wait(Duration::from_millis(4));
            self.shell.wait(Duration::from_millis(4));
        }
    }

    /// The centre and two lower corners of the content area in window geometry `g`.
    fn sample(&mut self, g: Geometry) -> Vec<(u8, u8, u8)> {
        let content = g.content();
        match self.c.readback() {
            Some(image) => [
                (content.width / 2, content.height / 2),
                (content.width - 12, content.height - 12),
                (12, content.height - 12),
            ]
            .iter()
            .map(|(x, y)| rgb(image.at(g.physical(content.x + x), g.physical(content.y + y))))
            .collect(),
            None => vec![],
        }
    }
}

/// Review finding 2 (rv8b): after the window grows (or shrinks) the tab keeps presenting: the
/// host registers a larger ring while the shell still holds the frame on screen, and removes
/// the old buffers as the shell releases them. The page then changes colour, and the tab
/// navigates; both must reach the screen.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r2_a_tab_keeps_presenting_after_its_window_is_resized() {
    let mut rows = vec![];
    for (name, width, height) in
        [("grow_once", 800u32, 600u32), ("shrink_once", 320, 240), ("grow_then_navigate", 800, 600)]
    {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        w.run_for(300);
        let rings = w.log_count("ring");
        let from = w.events.len();
        let mut g = geometry();
        g.width = width;
        g.height = height;
        w.c.resize(g);
        w.pump_plain(1500);
        let after_resize = w.sample(g);
        w.send_op(tab, json!({"op": "eval", "js": "document.body.style.background='#00ff00';1"}));
        w.pump_plain(1500);
        let after_colour = w.sample(g);
        let frames = w.op(tab, json!({"op": "frames"}));
        let mut navigated = None;
        if name == "grow_then_navigate" {
            let u = url("b", "/color?c=0000ff");
            let nav_from = w.events.len();
            let t0 = now_ms();
            w.shell.navigate(tab, &u, NavCause::User).unwrap();
            let mut shown = None;
            while now_ms() - t0 < 6000.0 && shown.is_none() {
                w.pump_plain(20);
                shown = w.uncovered_since(tab, nav_from).map(|t| t - t0);
            }
            w.pump_plain(500);
            navigated = Some((shown, w.sample(g)));
        }
        let failed = w.failed_since(from).map(|f| f.1);
        rows.push(json!({"case": name, "window": format!("{width}x{height}"), "rings_registered": w.log_count("ring") - rings,
                         "after_resize": format!("{after_resize:?}"), "after_green": format!("{after_colour:?}"), "frames": frames,
                         "navigated": format!("{navigated:?}"), "host_failed": failed, "errors": format!("{:?}", w.c.errors())}));
        assert!(failed.is_none(), "{name}: host failed {failed:?}");
        assert!(
            !after_colour.is_empty() && after_colour.iter().all(|c| near(*c, hex("00ff00"))),
            "{name}: the page's new colour never reached the screen: {after_colour:?}\n{}",
            w.diagnostics()
        );
        if let Some((shown, pixels)) = navigated {
            assert!(shown.is_some(), "{name}: the navigation after the resize never uncovered\n{}", w.diagnostics());
            assert!(pixels.iter().all(|c| near(*c, hex("0000ff"))), "{name}: {pixels:?}");
        }
    }
    report("r2_resize", json!(rows));
}

/// Review rv8 (contract §6.2): a window resized live for three seconds. The host registers a
/// ring only every few steps (sizes rounded up), never fails, and presents at the end.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r2_a_window_resized_live_for_three_seconds() {
    let mut rows = vec![];
    for (name, every, step) in [("grow_60_per_s", 2usize, 2u32), ("grow_30_per_s", 4, 4), ("grow_10_per_s", 12, 8)] {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        w.run_for(300);
        let from = w.events.len();
        let rings = w.log_count("ring");
        let t0 = now_ms();
        let mut g = geometry();
        let (mut n, mut steps) = (0usize, 0usize);
        while now_ms() - t0 < 3000.0 {
            if n % every == 0 {
                g.width += step;
                g.height += step / 2;
                w.c.resize(g);
                steps += 1;
            }
            n += 1;
            w.pump_plain(8);
        }
        w.pump_plain(800);
        w.send_op(tab, json!({"op": "eval", "js": "document.body.style.background='#00ff00';1"}));
        w.pump_plain(1200);
        let pixels = w.sample(g);
        let failed = w.failed_since(from).map(|f| f.1);
        let registered = w.log_count("ring") - rings;
        rows.push(json!({"case": name, "resizes": steps, "final": format!("{}x{}", g.width, g.height), "rings_registered": registered,
                         "pixels": format!("{pixels:?}"), "host_failed": failed}));
        assert!(failed.is_none(), "{name}: {failed:?}");
        assert!(pixels.iter().all(|c| near(*c, hex("00ff00"))), "{name}: {pixels:?}\n{}", w.diagnostics());
    }
    report("r2_live_resize", json!(rows));
}

/// Review finding 3 (rv7): typed addresses WebKit writes differently (case, dot segments,
/// encoding, default port, userinfo, a tab or a backslash) still load: the host recognises its
/// own navigation by the address WebKit recorded when it was issued, not only by the typed
/// string. All 13 forms must load, none re-issued or given up.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r3_typed_addresses_webkit_writes_differently_load() {
    let mut w = Wk::new(Opts::test());
    let port = server();
    let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
    let forms: Vec<(&str, String)> = vec![
        ("canonical", format!("http://a.localhost:{port}/color?c=00ff00&f=canonical")),
        ("no_path", format!("http://b.localhost:{port}")),
        ("upper_host", format!("http://A.LOCALHOST:{port}/color?c=00ff00&f=upper")),
        ("upper_scheme", format!("HTTP://a.localhost:{port}/color?c=00ff00&f=scheme")),
        ("space", format!("http://a.localhost:{port}/color?c=00ff00&f=a b")),
        ("non_ascii", format!("http://a.localhost:{port}/color?c=00ff00&f=caf\u{e9}")),
        ("dot_segments", format!("http://a.localhost:{port}/x/../color?c=00ff00&f=dots")),
        ("quote_pipe", format!("http://a.localhost:{port}/color?c=00ff00&f=a'b|c")),
        ("backslash", format!("http://a.localhost:{port}\\color?c=00ff00&f=backslash")),
        ("empty_fragment", format!("http://a.localhost:{port}/color?c=00ff00&f=hash#")),
        ("userinfo", format!("http://made-up-bank.example@a.localhost:{port}/color?c=00ff00&f=userinfo")),
        ("default_port_form", format!("http://a.localhost:0{port}/color?c=00ff00&f=port")),
        ("tab_inside", format!("http://a.localhost:{port}/color?c=00ff00&f=ta\tb")),
    ];
    let mut rows = vec![];
    let mut bad = vec![];
    for (name, typed) in forms {
        let before = url("a", &format!("/color?c=ff0000&before={name}"));
        assert!(w.goto_within(tab, &before, 6.0), "{name}: the page before did not show\n{}", w.diagnostics());
        let counts = |w: &Wk| {
            (w.log_count("page_nav_refused"), w.log_count("shell_nav_reissued"), w.log_count("shell_nav_given_up"))
        };
        let c0 = counts(&w);
        let from = w.events.len();
        let t0 = now_ms();
        let sent = w.shell.navigate(tab, &typed, NavCause::User);
        let ended = sent.is_ok().then(|| {
            w.try_until(12.0, |w| {
                let t = w.shell.tab(tab)?;
                (t.nav.pending().is_none() && (t.nav.failure().is_some() || w.uncovered_since(tab, from).is_some()))
                    .then(|| now_ms() - t0)
            })
        });
        w.run_for(300);
        let c1 = counts(&w);
        let t = w.shell.tab(tab).unwrap();
        let address = t.nav.url().to_owned();
        let failure = t.nav.failure().map(|f| format!("{:?}", f.kind));
        let centre = rgb(w.frames.last().unwrap().center);
        let loaded =
            if name == "no_path" { address.starts_with("http://b.localhost") } else { near(centre, hex("00ff00")) };
        let row = json!({"form": name, "navigate": format!("{:?}", sent.as_ref().map(|_| "sent")), "ended_ms": ended.flatten().map(f64::round),
                         "address": address, "failure": failure, "loaded": loaded, "own_navigation_refused": c1.0 - c0.0,
                         "reissued": c1.1 - c0.1, "given_up": c1.2 - c0.2});
        if !(loaded
            && failure.is_none()
            && c1.1 == c0.1
            && c1.2 == c0.2
            && ended.flatten().is_some_and(|ms| ms < 6000.0))
        {
            bad.push(row.clone());
        }
        rows.push(row);
    }
    report("r3_typed_forms", json!({"forms": rows.len(), "loaded": rows.len() - bad.len(), "rows": rows}));
    assert!(bad.is_empty(), "forms that did not load cleanly: {bad:#?}");
}

/// Review finding 4 (rv9): a document that keeps its content process busy from its first
/// line. Its commit still reaches the shell (the host waits at most 500 ms for the
/// document's own address), the shell gets a hang notice, and typed navigations leave it (the
/// host ends that content process and loads the address in a new one). A document busy for
/// 3 s recovers on its own.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r4_a_document_busy_from_its_first_line_can_be_left() {
    let mut rows = vec![];
    for (name, ms) in [("busy_3_s", 3000u64), ("busy_for_ever", 600000)] {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let from = w.events.len();
        let spin = url("b", &format!("/spin?ms={ms}&c=0000ff"));
        let t0 = now_ms();
        w.shell.navigate(tab, &spin, NavCause::User).unwrap();
        let commit = w.try_until(5.0, |w| w.committed_since(tab, from).map(|c| c.0 - t0));
        assert!(commit.is_some_and(|c| c < 2500.0), "{name}: no commit in time ({commit:?})\n{}", w.diagnostics());
        let mut row = json!({"case": name, "commit_ms": commit.map(f64::round)});
        if ms < 10000 {
            let back = w.try_until(10.0, |w| {
                let t = w.shell.tab(tab)?;
                (!t.hung && !t.cover.covered() && near(rgb(w.frames.last()?.center), hex("0000ff")))
                    .then(|| now_ms() - t0)
            });
            row["recovered_ms"] = json!(back.map(f64::round));
            assert!(back.is_some(), "{name}: never recovered\n{}", w.diagnostics());
        } else {
            let hung = w.try_until(6.0, |w| w.shell.tab(tab).is_some_and(|t| t.hung).then(|| now_ms() - t0));
            row["hang_notice_ms"] = json!(hung.map(f64::round));
            assert!(hung.is_some(), "{name}: the shell got no hang notice\n{}", w.diagnostics());
            let mut tries = vec![];
            for (what, u) in [
                ("same_site", url("b", "/color?c=00ff00&after=1")),
                ("another_site", url("c", "/color?c=00ff00&after=2")),
            ] {
                let t1 = now_ms();
                let arrived = w.goto_within(tab, &u, 12.0).then(|| now_ms() - t1);
                let failed = w.failed_since(from).map(|f| f.1);
                tries.push(json!({"typed": what, "arrived_ms": arrived.map(f64::round), "state": w.state(tab), "host_failed": failed}));
                assert!(arrived.is_some(), "{name}/{what}: the typed navigation never arrived\n{}", w.diagnostics());
                assert!(failed.is_none(), "{name}/{what}: {failed:?}");
            }
            row["then"] = json!(tries);
            row["replaced"] = json!(w.log_count("content_hung_replaced"));
        }
        rows.push(row);
    }
    report("r4_busy_document", json!(rows));
}

/// Review finding 5 (rv5): nothing may make WebKit skip its sandbox while the host says
/// `sandboxed: true`. Snap's variables in the pin: the supervisor refuses the pin. The same
/// variables reaching WebKit anyway (a test build sets them after the host's scrub): the host
/// finds a content process in its own namespaces and ends (`webkit_not_sandboxed`). A Flatpak
/// or container marker file: the host refuses to start unless the pin says
/// `--container-mode` (then the namespace check still holds). Baseline: every content process
/// is checked and in its own namespaces.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r5_nothing_turns_webkits_sandbox_off_quietly() {
    let snap = "SNAP=/snap/made-up/1;SNAP_NAME=made-up;SNAP_REVISION=1".to_owned();
    let markers = scratch("markers");
    fs::write(markers.join(".flatpak-info"), "[Application]\nname=org.example.MadeUp\n").unwrap();
    fs::create_dir_all(markers.join("run")).unwrap();
    let marker_root = markers.display().to_string();
    let product = || Opts { build: "product", variant: Variant::Product, allow_test: false, ..Opts::test() };
    let cases: Vec<(&str, Opts, &str)> = vec![
        ("baseline_product", product(), "shown"),
        ("baseline_test", Opts::test(), "shown"),
        (
            "snap_in_the_pin_product",
            Opts { env: vec![("SNAP", "/snap/made-up/1".into()), ("SNAP_NAME", "made-up".into())], ..product() },
            "refused",
        ),
        (
            "webkit_force_sandbox_in_the_pin",
            Opts { env: vec![("WEBKIT_FORCE_SANDBOX", "0".into())], ..Opts::test() },
            "refused",
        ),
        (
            "inspector_in_the_pin",
            Opts { env: vec![("WEBKIT_INSPECTOR_SERVER", "127.0.0.1:9333".into())], ..Opts::test() },
            "refused",
        ),
        (
            "snap_reaching_webkit",
            Opts { env: vec![("AXIO_TEST_UNSCRUBBED_ENV", snap.clone())], ..Opts::test() },
            "fatal",
        ),
        (
            "flatpak_marker",
            Opts { env: vec![("AXIO_TEST_MARKER_ROOT", marker_root.clone())], ..Opts::test() },
            "refused",
        ),
        (
            "flatpak_marker_container_mode",
            Opts {
                env: vec![("AXIO_TEST_MARKER_ROOT", marker_root.clone())],
                args: vec!["--container-mode"],
                ..Opts::test()
            },
            "shown",
        ),
    ];
    let mut rows = BTreeMap::new();
    let mut bad = vec![];
    for (name, opts, expect) in cases {
        let test_build = opts.build == "test";
        let mut w = Wk::new(opts);
        let from = w.events.len();
        // A pin the supervisor refuses fails the open itself.
        let tab = match w.shell.open_tab(w.slot.clone(), &url("a", "/color?c=ff0000"), NavCause::User, true) {
            Ok(tab) => tab,
            Err(refusal) => {
                let row = json!({"expect": expect, "outcome": "open refused", "refusal": refusal.reason()});
                if expect != "refused" {
                    bad.push(name);
                }
                rows.insert(name, row);
                continue;
            }
        };
        w.c.select(&mut w.shell, tab);
        let outcome = w.try_until(15.0, |w| {
            if let Some(f) = w.failed_since(from) {
                return Some(("failed", f.1));
            }
            w.uncovered_since(tab, from).map(|_| ("shown", String::new()))
        });
        // A shown tab: wait for the check of its content process, then a few more seconds for
        // a later fatal.
        let mut verified = 0;
        if matches!(outcome, Some(("shown", _))) {
            w.run_for(1500);
            verified = w.log_count("sandbox_verified");
        }
        let failed = w.failed_since(from).map(|f| f.1);
        let committed = w.committed_since(tab, from).map(|c| c.0);
        let log = fs::read_to_string(&w.log).unwrap_or_default();
        let missing = log.lines().any(|l| l.starts_with("axio-wpe sandbox_missing"));
        let refused_start = log.lines().any(|l| l.starts_with("axio-wpe refusing to start"));
        let mut outside = 0;
        if failed.is_none() && test_build {
            let p = w.op(tab, json!({"op": "processes"}));
            let host = p["processes"]["host"].as_i64().unwrap_or(0) as i32;
            for c in p["processes"]["content"].as_array().cloned().unwrap_or_default() {
                let pid = c["pid"].as_i64().unwrap_or(0) as i32;
                let ns = |pid: i32, which: &str| fs::read_link(format!("/proc/{pid}/ns/{which}")).ok();
                if ns(pid, "mnt") == ns(host, "mnt") || ns(pid, "pid") == ns(host, "pid") {
                    outside += 1;
                }
            }
        }
        let row = json!({"expect": expect, "outcome": format!("{outcome:?}"), "host_failed": failed, "sandbox_verified": verified,
                         "sandbox_missing_logged": missing, "committed": committed.is_some(), "refused_to_start": refused_start, "content_outside": outside,
                         "hello": w.hello_line()});
        let ok = match expect {
            "shown" => failed.is_none() && verified >= 1 && outside == 0,
            // The supervisor reports a host's fatal as `host_reported_fatal`; its reason is in the log.
            // ... and before the unsandboxed process got its document (the gate: the policy
            // question of the main-frame response).
            "fatal" => failed.as_deref() == Some("host_reported_fatal") && missing && committed.is_none(),
            _ => failed.is_some() && !matches!(outcome, Some(("shown", _))),
        };
        if !ok {
            bad.push(name);
        }
        rows.insert(name, row);
    }
    report("r5_sandbox", json!(rows));
    assert!(bad.is_empty(), "cases not as expected: {bad:?}\n{rows:#?}");
}

/// Re-check problem A (rc5b): a page that starts a cross-site navigation every 2 or 20 ms
/// (each answers after 400 ms, so none commits; each start brings up a content process and
/// the next start ends it) must not end its host: a content process that is exiting has no
/// namespaces left to read and is not an unsandboxed one. `AXIO_WPE_R7_ROUNDS` hosts per pace
/// (default 5), `AXIO_WPE_R7_SECS` seconds each (default 10). A second tab of the identity
/// stays up too.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r7_a_page_that_keeps_starting_content_processes_does_not_end_its_host() {
    let rounds = rounds_env("AXIO_WPE_R7_ROUNDS", 5);
    let secs = rounds_env("AXIO_WPE_R7_SECS", 10) as f64;
    let port = server();
    let mut rows = vec![];
    for every in [2u64, 20] {
        for i in 0..rounds {
            let mut w = Wk::new(Opts::test());
            let (tab, _) = w.open_shown_when_quiet(&url("a", &format!("/color?c=ff0000&r7={every}x{i}")));
            let other = w.shell.open_tab(w.slot.clone(), &url("c", "/color?c=0000ff"), NavCause::User, false).ok();
            w.run_for(400);
            let from = w.events.len();
            let lines = w.log_lines();
            let list: Vec<String> = ["b", "c", "d", "e"]
                .iter()
                .map(|h| format!("http://{h}.localhost:{port}/rv-slow?d=400&c=00ff00&k={every}x{i}"))
                .collect();
            let js = format!(
                "var L={};var n=0;setInterval(function(){{location.href=L[n++%L.length]}},{every});1",
                serde_json::to_string(&list).unwrap()
            );
            let t0 = now_ms();
            w.send_op(tab, json!({"op": "eval", "js": js}));
            let failed = w.try_until(secs, |w| w.failed_since(from));
            let log = w.log_since(lines);
            let count = |k: &str| log.iter().filter(|l| l.starts_with(&format!("axio-wpe {k} "))).count();
            let why: Vec<&String> = log
                .iter()
                .filter(|l| {
                    ["sandbox_unverifiable", "sandbox_missing", "sandbox_no_content_process", "fatal"]
                        .iter()
                        .any(|k| l.starts_with(&format!("axio-wpe {k}")))
                })
                .collect();
            let other_up = other.is_some_and(|o| w.shell.tab(o).is_some_and(|t| t.binding.is_some()));
            rows.push(json!({"page_navigates_every_ms": every, "round": i, "host_ended": failed.as_ref().map(|f| f.1.clone()),
                             "after_ms": failed.as_ref().map(|f| (f.0 - t0).round()), "host_log": why,
                             "content_processes_verified": count("sandbox_verified"), "not_yet": count("sandbox_not_yet"),
                             "other_tab_up": other_up, "load": load_avg()}));
        }
    }
    let ended = rows.iter().filter(|r| !r["host_ended"].is_null() || r["other_tab_up"] != json!(true)).count();
    report("r7_page_starts_content_processes", json!({"hosts": rows.len(), "hosts_ended": ended, "rows": rows}));
    assert_eq!(ended, 0, "{rows:#?}");
}

/// Re-check problem B (rc3): a page starts a navigation to another address every 2 ms (other
/// sites, another query, a fragment, the typed address spelled differently); 40 to 100 ms
/// later the user types an address. A navigation the page started before the user's, already
/// allowed, may commit over it: that commit is the page's (nav 0), and the user's navigation
/// ends exactly once, in its own commit (of the typed document) or one `nav_fail`. Controls:
/// a typed redirect and a typed address with no page navigating, each its own commit.
/// `AXIO_WPE_R8_ROUNDS` per case (default 8).
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r8_a_page_navigation_under_way_never_commits_as_the_users() {
    let rounds = rounds_env("AXIO_WPE_R8_ROUNDS", 8);
    let port = server();
    let mut w = Wk::new(Opts::test());
    let mut rows = vec![];
    for case in [
        "near_misses",
        "near_misses_typed_as_webkit_spells_it",
        "the_same_address",
        "redirect_quiet_page",
        "quiet_page",
    ] {
        for i in 0..rounds {
            let (tab, _) = w.open_shown_when_quiet(&url("a", &format!("/color?c=ff0000&r8={case}{i}")));
            let spelled = format!("http://b.localhost:{port}/rv-slow?d=400&c=0000ff&k={case}{i}");
            let typed = match case {
                "near_misses_typed_as_webkit_spells_it" | "quiet_page" => spelled.clone(),
                "redirect_quiet_page" => {
                    format!(
                        "http://b.localhost:{port}/redirect?to={}",
                        spelled
                            .replace(':', "%3A")
                            .replace('/', "%2F")
                            .replace('?', "%3F")
                            .replace('&', "%26")
                            .replace('=', "%3D")
                    )
                }
                _ => format!("http://B.LOCALHOST:{port}/x/../rv-slow?d=400&c=0000ff&k={case}{i}"),
            };
            let green = spelled.replace("0000ff", "00ff00");
            let list: Vec<String> = match case {
                "the_same_address" => vec![spelled.clone(), typed.clone()],
                "redirect_quiet_page" | "quiet_page" => vec![],
                _ => vec![
                    format!("{green}&x=1"),
                    green.replace("b.localhost", "c.localhost"),
                    green.clone(),
                    format!("{green}#f"),
                    typed.replace("B.LOCALHOST", "C.LOCALHOST").replace("0000ff", "00ff00"),
                    format!("{}/", green.replace("/rv-slow", "/rv-slow/..//rv-slow")),
                ],
            };
            let from = w.events.len();
            let lines = w.log_lines();
            if !list.is_empty() {
                let js = format!(
                    "var L={};var n=0;setInterval(function(){{location.href=L[n++%L.length]}},2);1",
                    serde_json::to_string(&list).unwrap()
                );
                w.send_op(tab, json!({"op": "eval", "js": js}));
                w.run_for(40 + (i as u64 * 23) % 60);
            }
            w.shell.navigate(tab, &typed, NavCause::User).unwrap();
            let nav = w.shell.tab(tab).and_then(|t| t.nav.pending().map(|p| p.nav)).unwrap_or(0);
            let mine = format!(" nav={nav} ");
            let ends = |w: &Wk| -> Vec<String> {
                w.log_since(lines)
                    .into_iter()
                    .filter(|l| {
                        (l.starts_with("axio-wpe commit ") || l.starts_with("axio-wpe nav_fail "))
                            && format!("{l} ").contains(&mine)
                    })
                    .collect()
            };
            let ended = w.try_until(10.0, |w| (!ends(w).is_empty()).then_some(()));
            w.run_for(700);
            let end = ends(&w);
            let by_commit = end.iter().any(|l| l.starts_with("axio-wpe commit "));
            let failed = w.failed_since(from).map(|f| f.1);
            let document = if failed.is_some() {
                String::new()
            } else {
                // Stop the page's loop, then ask the document where it is.
                w.op_value(tab, json!({"op": "eval", "js": "for(var k=1;k<99999;k++)clearInterval(k);location.href"}))
                    .as_str()
                    .unwrap_or("")
                    .to_owned()
            };
            let log = w.log_since(lines);
            let count = |k: &str| log.iter().filter(|l| l.starts_with(&format!("axio-wpe {k} "))).count();
            let row = json!({"case": case, "round": i, "nav": nav, "ended": ended.is_some(), "ends": end.len(), "by_commit": by_commit,
                             "document": document, "document_is_typed": document == spelled, "address": w.url_of(tab),
                             "page_commits_over": count("page_commit_over_shell_nav"), "reissued": count("shell_nav_reissued"),
                             "given_up": count("shell_nav_given_up"), "commit_url_differs": count("commit_url_differs"),
                             "page_navigations_refused": count("page_nav_refused"), "host_failed": failed});
            // Its own commit is of the typed document; after a nav_fail the document is
            // whatever committed, under its own address (I3).
            let ok = row["host_failed"].is_null()
                && end.len() == 1
                && row["commit_url_differs"] == json!(0)
                && (!by_commit || row["document_is_typed"] == json!(true))
                && (!case.contains("quiet") || by_commit);
            rows.push(json!({"ok": ok, "row": row}));
            if failed.is_some() || w.shell.tab(tab).is_none_or(|t| t.binding.is_none()) {
                drop(w);
                w = Wk::new(Opts::test());
                continue;
            }
            w.shell.close_tab(tab);
            w.run_for(80);
        }
    }
    let bad: Vec<&Value> = rows.iter().filter(|r| r["ok"] != json!(true)).collect();
    let over = rows.iter().filter_map(|r| r["row"]["page_commits_over"].as_u64()).sum::<u64>();
    report(
        "r8_page_navigation_under_way",
        json!({"typed": rows.len(), "not_as_expected": bad.len(), "page_commits_over_the_users": over, "rows": rows}),
    );
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Re-check 2 (rc7): a page's navigation that goes through a redirect while the user's is
/// pending. The page starts a navigation every 2 ms; 40 to 100 ms later the user types an
/// address (it answers after 400 ms). Cases:
///  - `page_redirect_other_site` / `page_redirect_own_site`: the page's navigations go to a
///    redirector (another site / the page's own) that answers after 80 ms with a redirect to
///    the page's choice (green, a third site);
///  - `to_the_typed_redirects_target`: the typed address redirects to T and the page
///    navigates to T itself (T is green for a page's request, blue for a typed one);
///  - `to_the_typed_address`: the page navigates to the typed address itself.
///
/// No page document may be reported as the user's; every typed navigation ends exactly once;
/// the first three cases end in the typed navigation's own document (the fourth may end in
/// one `nav_fail`: the page's loads are taken for the shell's and cancel it).
/// `AXIO_WPE_R9_ROUNDS` per case (default 8).
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r9_a_page_redirect_never_commits_as_the_users() {
    let rounds = rounds_env("AXIO_WPE_R9_ROUNDS", 8);
    let port = server();
    let enc = |u: &str| {
        u.replace('%', "%25")
            .replace(':', "%3A")
            .replace('/', "%2F")
            .replace('?', "%3F")
            .replace('&', "%26")
            .replace('=', "%3D")
    };
    let mut rows = vec![];
    for case in
        ["page_redirect_other_site", "page_redirect_own_site", "to_the_typed_redirects_target", "to_the_typed_address"]
    {
        // A host per case: the page starts content processes as fast as it navigates (VM load
        // in the hundreds over 32 rounds of one host), and a slow open is not what is tested.
        let mut w = Wk::new(Opts::test());
        // The last case's page starts a content process per navigation, each taken for the
        // shell's (VM load near 1000 over 8 rounds): half the rounds.
        let n = if case == "to_the_typed_address" { rounds.div_ceil(2) } else { rounds };
        for i in 0..n {
            let (tab, _) = w.open_shown_when_quiet(&url("a", &format!("/color?c=ff0000&r9={case}{i}")));
            let who = format!("http://c.localhost:{port}/rv-who?d=300&k={case}{i}");
            let green = format!("http://d.localhost:{port}/rv-slow?d=100&c=00ff00&k={case}{i}");
            let blue = format!("http://b.localhost:{port}/rv-slow?d=400&c=0000ff&k={case}{i}");
            let (typed, own, base) = match case {
                "page_redirect_other_site" => {
                    (blue.clone(), blue.clone(), format!("http://c.localhost:{port}/rv-redir?d=80&to={}", enc(&green)))
                }
                "page_redirect_own_site" => {
                    (blue.clone(), blue.clone(), format!("http://a.localhost:{port}/rv-redir?d=80&to={}", enc(&green)))
                }
                "to_the_typed_redirects_target" => {
                    (format!("http://b.localhost:{port}/rv-redir?d=60&to={}", enc(&who)), who.clone(), who.clone())
                }
                _ => (who.clone(), who.clone(), who.clone()),
            };
            let vary = case.starts_with("page_redirect");
            let from = w.events.len();
            let lines = w.log_lines();
            let js = format!(
                "var B={};var n=0;setInterval(function(){{location.href={}}},2);1",
                serde_json::to_string(&base).unwrap(),
                if vary { "B+'&n='+(n++)" } else { "B" }
            );
            w.send_op(tab, json!({"op": "eval", "js": js}));
            w.run_for(40 + (i as u64 * 23) % 60);
            w.shell.navigate(tab, &typed, NavCause::User).unwrap();
            let nav = w.shell.tab(tab).and_then(|t| t.nav.pending().map(|p| p.nav)).unwrap_or(0);
            let mine = format!(" nav={nav} ");
            let ends = |w: &Wk| -> Vec<String> {
                w.log_since(lines)
                    .into_iter()
                    .filter(|l| {
                        (l.starts_with("axio-wpe commit ") || l.starts_with("axio-wpe nav_fail "))
                            && format!("{l} ").contains(&mine)
                    })
                    .collect()
            };
            w.try_until(12.0, |w| (!ends(w).is_empty()).then_some(()));
            w.run_for(900);
            let end = ends(&w);
            let by_commit = end.iter().any(|l| l.starts_with("axio-wpe commit "));
            let failed = w.failed_since(from).map(|f| f.1);
            let (document, title) = if failed.is_some() {
                (String::new(), String::new())
            } else {
                let v = w.op_value(tab, json!({"op": "eval", "js": "for(var k=1;k<99999;k++)clearInterval(k);location.href+'|'+document.title"}));
                let s = v.as_str().unwrap_or("").to_owned();
                s.split_once('|').map(|(a, b)| (a.to_owned(), b.to_owned())).unwrap_or((s.clone(), String::new()))
            };
            // The typed navigation ended in a commit, and the tab holds the page's document.
            let pages_as_users = by_commit && (title == "asked by a page" || document.starts_with(&green));
            let own_document = document == own && title != "asked by a page";
            let log = w.log_since(lines);
            let count = |k: &str| log.iter().filter(|l| l.starts_with(&format!("axio-wpe {k} "))).count();
            let ok = failed.is_none()
                && end.len() == 1
                && !pages_as_users
                && (!by_commit || own_document)
                && (case == "to_the_typed_address" || (by_commit && own_document));
            rows.push(json!({"ok": ok, "case": case, "round": i, "nav": nav, "ends": end.len(), "by_commit": by_commit,
                             "PAGES_DOCUMENT_AS_THE_USERS": pages_as_users, "own_document": own_document, "document": document, "title": title,
                             "address": w.url_of(tab), "redirects_not_recorded": count("redirect_not_recorded"),
                             "page_commits_over": count("page_commit_over_shell_nav"), "reissued": count("shell_nav_reissued"),
                             "given_up": count("shell_nav_given_up"), "commit_url_differs": count("commit_url_differs"), "host_failed": failed, "load": load_avg()}));
            eprintln!("R9ROW {}", rows.last().unwrap());
            if !ok {
                // The host's own order of events for a round that went wrong.
                for l in log.iter().filter(|l| !l.starts_with("axio-wpe page_nav_refused")) {
                    eprintln!("R9LOG {case} {i} {l}");
                }
            }
            if w.failed_since(from).is_some() || w.shell.tab(tab).is_none_or(|t| t.binding.is_none()) {
                drop(w);
                w = Wk::new(Opts::test());
                continue;
            }
            w.shell.close_tab(tab);
            w.run_for(80);
        }
    }
    let mut per_case = serde_json::Map::new();
    for r in &rows {
        let e = per_case.entry(r["case"].as_str().unwrap().to_owned()).or_insert_with(|| json!({"typed": 0, "pages_document_as_the_users": 0, "own_commit": 0, "nav_fail": 0, "not_once": 0, "redirects_not_recorded": 0}));
        let add = |e: &mut Value, k: &str, v: u64| e[k] = json!(e[k].as_u64().unwrap() + v);
        add(e, "typed", 1);
        add(e, "pages_document_as_the_users", u64::from(r["PAGES_DOCUMENT_AS_THE_USERS"] == json!(true)));
        add(e, "own_commit", u64::from(r["by_commit"] == json!(true) && r["own_document"] == json!(true)));
        add(e, "nav_fail", u64::from(r["by_commit"] == json!(false) && r["ends"] == json!(1)));
        add(e, "not_once", u64::from(r["ends"] != json!(1)));
        add(e, "redirects_not_recorded", r["redirects_not_recorded"].as_u64().unwrap_or(0));
    }
    let bad: Vec<&Value> = rows.iter().filter(|r| r["ok"] != json!(true)).collect();
    report(
        "r9_page_redirect_while_pending",
        json!({"typed": rows.len(), "not_as_expected": bad.len(), "per_case": per_case, "rows": rows}),
    );
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Review finding 6: WebKit's network process is not in bubblewrap (a decided gap, README):
/// a compromised one can leave the host's process group and session. The kill still reaches
/// it. A test op plays that process: a child of the host that calls setsid() and starts a
/// process of its own. Nothing of it outlives the host, whether the last tab closes, the
/// host gets SIGTERM, or the host is killed (SIGKILL: the supervisor's own tree kill).
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn r6_a_process_in_a_session_of_its_own_does_not_outlive_the_host() {
    let mut rows = vec![];
    for how in ["close_last_tab", "sigterm_host", "sigkill_host"] {
        let mut w = Wk::new(Opts::test());
        let (tab, _) = w.open_shown(&url("a", "/color?c=ff0000"));
        let escape = w.op(tab, json!({"op": "escape"}));
        let child = escape["child"].as_i64().unwrap_or(0) as i32;
        let grandchild = escape["grandchild"].as_i64().unwrap_or(0) as i32;
        assert!(child > 0 && grandchild > 0, "{escape}");
        let session = |p: i32| {
            fs::read_to_string(format!("/proc/{p}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(3).map(str::to_owned)))
        };
        assert_eq!(session(child), Some(child.to_string()), "the child did not leave the host's session");
        let host = w.host_pid(tab);
        let mut pids: Vec<i32> = w.processes(tab);
        pids.extend([child, grandchild]);
        // The supervisor remembers the tree every 500 ms.
        w.run_for(800);
        let t0 = now_ms();
        match how {
            "close_last_tab" => {
                w.shell.close_tab(tab);
                w.shell.stop_idle_hosts();
            }
            // SAFETY: the test's own host.
            "sigterm_host" => unsafe {
                libc::kill(host, libc::SIGTERM);
            },
            _ => unsafe {
                libc::kill(host, libc::SIGKILL);
            },
        }
        let gone = w.try_until(8.0, |w| {
            (w.shell.supervisor().hosts().is_empty() && pids.iter().all(|p| !alive(*p))).then(|| now_ms() - t0)
        });
        let left: Vec<i32> = pids.iter().copied().filter(|p| alive(*p)).collect();
        rows.push(json!({"how": how, "processes": pids.len(), "all_gone_ms": gone.map(f64::round), "left": left}));
        assert!(left.is_empty(), "{how}: left after the host: {left:?}");
    }
    report("r6_escapee", json!(rows));
}

/// Review (Astra, 12 Dec): text editing in WPE with the keys exactly as the shell's GPUI page
/// element sends them on Linux (`apps/native/shell-ui` `hid_from_name`, checked there by
/// `the_page_gets_editing_keys_with_their_codes_and_their_releases`): the W3C code as a HID
/// usage, the text on the press only, then the release. The field's text and caret after
/// `abc`, Left, Backspace (`ac`, 1), Home, Delete (`c`, 0), End and a key that types `é`
/// (`cé`, 2), Shift-Left and `x` (`cx`, 2). The page sees a keyup for every key with a code.
/// Measured, not asserted: an input method's commit (`ü`); this host does not take
/// composition (it answers `not_consumed`), and the shell's Linux page has no input method.
#[test]
#[ignore = "needs AXIO_WPE_BUILD (Linux, WPE WebKit)"]
fn text_editing_with_the_shells_keys() {
    use native_compositor::input::{Input, MOD_SHIFT};
    use native_surface::wire::{ImeCommit, Key, KeyKind};
    let mut w = Wk::new(Opts::test());
    let (tab, _) = w.open_shown(&url("a", "/input"));
    w.c.set_page_focus(true);
    let focused =
        w.op_value(tab, json!({"op": "eval", "js": "document.getElementById('t').focus(); document.activeElement.id"}));
    assert_eq!(focused, json!("t"));
    let state = |w: &mut Wk| -> String {
        w.run_for(150);
        w.op_value(tab, json!({"op": "eval", "js": "(t=>[t.value,t.selectionStart,t.selectionEnd].join('|'))(document.getElementById('t'))"}))
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    let mut routed = vec![];
    let mut press = |w: &mut Wk, usage: u32, modifiers: u32, text: &str| {
        let code = if usage == 0 { 0 } else { 0x07_0000 | usage };
        for kind in [KeyKind::Down, KeyKind::Up] {
            let key = Key {
                target: 0,
                input_seq: 0,
                document_generation: 0,
                timestamp_ns: 0,
                modifiers,
                code,
                native_code: 0,
                kind,
                text: if kind == KeyKind::Down { text.encode_utf16().collect() } else { Vec::new() },
            };
            routed.push(format!("{:?}", w.c.key(&w.shell, key)));
            w.run_for(30);
        }
    };
    let mut steps = vec![];
    for (usage, text) in [(0x04, "a"), (0x05, "b"), (0x06, "c")] {
        press(&mut w, usage, 0, text);
    }
    steps.push(("abc", state(&mut w)));
    press(&mut w, 0x50, 0, ""); // Left
    press(&mut w, 0x2A, 0, ""); // Backspace
    steps.push(("left backspace", state(&mut w)));
    press(&mut w, 0x4A, 0, ""); // Home
    press(&mut w, 0x4C, 0, ""); // Delete
    steps.push(("home delete", state(&mut w)));
    press(&mut w, 0x4D, 0, ""); // End
    press(&mut w, 0, 0, "é"); // a layout's key that types é (GPUI: no HID code)
    steps.push(("end é", state(&mut w)));
    press(&mut w, 0x50, MOD_SHIFT, ""); // Shift-Left
    press(&mut w, 0x1B, 0, "x");
    steps.push(("shift-left x", state(&mut w)));
    let keys = w
        .op_value(tab, json!({"op": "eval", "js": "JSON.stringify(__log.filter(x=>x.e=='keydown'||x.e=='keyup').map(x=>x.e.slice(3)+':'+x.key))"}))
        .as_str()
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default();
    // The input method's commit (measured only).
    let ime = w.c.send_input(
        &w.shell,
        None,
        Input::ImeCommit(ImeCommit {
            target: 0,
            input_seq: 0,
            document_generation: 0,
            replacement: None,
            relative_cursor: 0,
            text: "ü".encode_utf16().collect(),
        }),
    );
    let after_ime = state(&mut w);
    report(
        "text_editing",
        json!({"steps": steps, "dom_keys": keys, "routed": routed, "ime_commit": format!("{ime:?}"), "after_ime": after_ime, "load": load_avg()}),
    );
    assert!(routed.iter().all(|r| r.starts_with("Page")), "{routed:?}");
    let want = [
        ("abc", "abc|3|3"),
        ("left backspace", "ac|1|1"),
        ("home delete", "c|0|0"),
        ("end é", "cé|2|2"),
        ("shift-left x", "cx|2|2"),
    ];
    for ((step, got), (_, expected)) in steps.iter().zip(want) {
        assert_eq!(got, expected, "after {step}: {steps:?}");
    }
    let downs: Vec<&str> = keys.iter().filter_map(|k| k.strip_prefix("down:")).collect();
    let ups: Vec<&str> = keys.iter().filter_map(|k| k.strip_prefix("up:")).collect();
    assert_eq!(downs.len(), 11, "{keys:?}");
    // Every key with a code has its keyup; the é key (no code, no text on release) cannot be
    // named by the host on release (measured in the report).
    for k in ["a", "b", "c", "ArrowLeft", "Backspace", "Home", "Delete", "End", "x"] {
        assert!(ups.contains(&k), "no keyup for {k}: {keys:?}");
    }
}
