//! The compositor over the shell and the fake engine host (`axio-fake-host`, built by
//! native-engine: run `cargo test -p native-engine -p native-compositor`), rendering
//! headless and reading back its own output after every refresh.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use native_compositor::scene::{decode_frame_pixel, decode_tag, is_cover, origin_tag, Geometry, Image, Scene, TAGS};
use native_compositor::{Backend, Compositor, Config, FrameReport, Presented};
use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::Presentation;
use native_engine::supervisor::write_pin;
use native_engine::{Command, HostSpec, SlotKey, SupervisorConfig};
use native_shell::{NavCause, Shell, ShellConfig, ShellEvent, Tab, TabId};
use serde_json::{json, Value};

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn scratch(what: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("axio-nc-{}-{what}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

pub(crate) fn fake_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let exe = std::env::current_exe().unwrap();
        let built = exe.parent().unwrap().parent().unwrap().join("axio-fake-host");
        assert!(
            built.exists(),
            "{} is missing: run `cargo test -p native-engine -p native-compositor`",
            built.display()
        );
        let dir = scratch("fake-root");
        fs::copy(&built, dir.join("axio-fake-host")).unwrap();
        dir
    })
}

pub fn slot() -> SlotKey {
    SlotKey { engine: "fake".into(), identity: 1 }
}

pub const GEOMETRY: Geometry = Geometry { width: 320, height: 200, scale_120: 120 };

/// What one refresh showed, decoded from the read-back image.
#[derive(Clone, Debug)]
pub struct Seen {
    pub report: FrameReport,
    /// The chip colour index of the address line.
    pub tag: Option<usize>,
    /// Every distinct frame colour in the content area: (target % 6, gen % 8).
    pub frames: Vec<(u64, u64)>,
    /// The content area's centre is the cover (or a panel).
    pub cover: bool,
    /// The content area's centre pixel (BGRA).
    pub center: u32,
    /// The shell's record at that refresh.
    pub url: String,
    pub origin: String,
    pub target: Option<u64>,
    pub committed: u64,
}

pub struct Fx {
    pub shell: Shell,
    pub c: Compositor,
    pub log: PathBuf,
    pub seen: Vec<ShellEvent>,
    pub frames: Vec<Seen>,
    /// The backend shows frame pixels (Linux: the software compositor reads shm).
    pub pixels: bool,
}

pub fn fx() -> Fx {
    fx_with(Presentation::Frames)
}

pub fn fx_with(presentation: Presentation) -> Fx {
    fx_args(presentation, &[])
}

/// The fake host with more arguments (`--layer manual`, ...).
pub fn fx_args(presentation: Presentation, extra: &[&str]) -> Fx {
    let mut arguments = vec!["--scenario", "good", "--heartbeat-ms", "100", "--presentation", presentation.name()];
    arguments.extend_from_slice(extra);
    fx_exec(presentation, fake_root(), "axio-fake-host", &arguments)
}

/// What the spy saw in one `Backend::commit`: (txn, cover up, address line, remote id, the
/// address line's secure mark).
pub type Commits = Rc<RefCell<Vec<(u64, bool, String, Option<u32>, bool)>>>;

/// A hook into each transaction while the backend commits it.
pub type During = Box<dyn FnMut(u64, &Scene)>;

/// The headless backend with two things a test chooses: the answer of the remote-layer
/// self-test, and a look at every transaction while it is being committed (from the
/// security review's probes).
pub struct Spy {
    pub inner: Box<dyn Backend>,
    pub remote: Result<(), String>,
    pub commits: Commits,
    pub during: Option<During>,
    /// A slow display: presentation callbacks come this many refreshes late.
    pub lag: usize,
    held: VecDeque<Vec<Presented>>,
    /// The frames of every committed scene, by transaction.
    pub scenes: Scenes,
}

/// (txn, frames in its scene as (target, frame_id)).
pub type Scenes = Rc<RefCell<Vec<(u64, Vec<(u64, u64)>)>>>;

impl Backend for Spy {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn commit(&mut self, txn: u64, geometry: &Geometry, scene: &Scene) {
        self.inner.commit(txn, geometry, scene);
        self.commits.borrow_mut().push((
            txn,
            scene.cover.is_some(),
            scene.chrome.address.clone(),
            scene.remote,
            scene.chrome.secure,
        ));
        let frames = scene.content.iter().chain(scene.popup.iter().map(|(f, ..)| f)).map(|f| (f.target, f.frame_id));
        self.scenes.borrow_mut().push((txn, frames.collect()));
        if let Some(during) = self.during.as_mut() {
            during(txn, scene);
        }
    }
    fn poll(&mut self) -> Vec<Presented> {
        self.held.push_back(self.inner.poll());
        if self.held.len() > self.lag {
            self.held.pop_front().unwrap_or_default()
        } else {
            Vec::new()
        }
    }
    fn in_use(&self, channel: u64, target: u64, buffer_id: u32) -> bool {
        self.inner.in_use(channel, target, buffer_id)
    }
    fn readback(&mut self) -> Option<Image> {
        self.inner.readback()
    }
    fn reset(&mut self) {
        self.inner.reset()
    }
    fn remote_layer(&self) -> Result<(), String> {
        self.remote.clone()
    }
}

/// A fixture whose compositor draws with [`Spy`] (installed before any host starts).
pub fn spy_fx(
    presentation: Presentation,
    extra: &[&str],
    remote: Result<(), String>,
    during: Option<During>,
) -> (Fx, Commits) {
    let mut f = fx_args(presentation, extra);
    let commits: Commits = Rc::default();
    let spy = Spy::new(remote, commits.clone(), during, 0, Rc::default());
    f.c = Compositor::new(Box::new(spy), Config { geometry: GEOMETRY, ..Config::default() }, &mut f.shell);
    (f, commits)
}

impl Spy {
    pub fn new(
        remote: Result<(), String>,
        commits: Commits,
        during: Option<During>,
        lag: usize,
        scenes: Scenes,
    ) -> Spy {
        Spy { inner: backend(), remote, commits, during, lag, held: VecDeque::new(), scenes }
    }
}

/// Frames mode over a display that reports presentation `lag` refreshes late.
pub fn slow_display_fx(lag: usize) -> (Fx, Scenes) {
    let mut f = fx();
    let scenes: Scenes = Rc::default();
    let remote = Err("private_api_missing: none".to_owned());
    let spy = Spy::new(remote, Rc::default(), None, lag, scenes.clone());
    f.c = Compositor::new(Box::new(spy), Config { geometry: GEOMETRY, ..Config::default() }, &mut f.shell);
    (f, scenes)
}

/// Remote-layer mode with the self-test answer `remote` (the headless backends have no
/// remote layer; the scene still carries the id, and the rules are the same).
pub fn remote_fx(remote: Result<(), String>, extra: &[&str], during: Option<During>) -> (Fx, Commits) {
    spy_fx(Presentation::RemoteLayer, extra, remote, during)
}

/// A real engine host behind the fake host's control bridge: a script starts the fake host
/// with `bridge` arguments (it speaks the shell's control channel for the real host), then
/// execs `exec`, so the process the supervisor spawned (and pins) is the real host.
fn fx_script(bridge: &str, exec: &str) -> Fx {
    let root = scratch("bridge-root");
    fs::copy(fake_root().join("axio-fake-host"), root.join("axio-fake-host")).unwrap();
    // FIFOs open in the same order on both sides (`to` first), or both block.
    let script = format!(
        "#!/bin/sh\n\
         dir=$(dirname \"$0\")\n\
         fifo=$(mktemp -d)\n\
         mkfifo \"$fifo/to\" \"$fifo/from\"\n\
         \"$dir/axio-fake-host\" {bridge} --heartbeat-ms 100 --presentation frames >\"$fifo/to\" <\"$fifo/from\" 4<&- &\n\
         exec {exec} <\"$fifo/to\" >\"$fifo/from\"\n"
    );
    fs::write(root.join("axio-bridge.sh"), script).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("axio-bridge.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fx_exec(Presentation::Frames, &root, "axio-bridge.sh", &[])
}

/// The Chromium host's Linux surface producer (`axio-selftest`): its surface channel at
/// fd 3, its commit and first_paint lines bridged (`--bridge`).
pub fn fx_bridge(producer: &Path, env: &[(&str, &str)]) -> Fx {
    let env: String = env.iter().map(|(k, v)| format!("{k}={v} ")).collect();
    fx_script("--bridge", &format!("env {env}\"{}\" 3<&4 4<&-", producer.display()))
}

/// A host that says hello (the fake host's bridge does, for it) and then never connects its
/// surface channel: `exec` runs as the spawned process.
pub fn fx_quiet(exec: &Path) -> Fx {
    fx_script("--bridge", &format!("\"{}\"", exec.display()))
}

/// The slot of [`fx_chromium`].
pub fn chromium_slot() -> SlotKey {
    SlotKey { engine: "chromium".into(), identity: 1 }
}

/// The Chromium host itself (test build): started by the supervisor from a pin of its app
/// bundle (macOS: `<app>/Contents/MacOS/AxioChromiumHost`; Linux: its output directory),
/// speaking `axio-control/1`; every host name maps to 127.0.0.1 (`--test-map-hosts`), a
/// scratch profile. The build id is the one `build_mac.sh`/`build_linux.sh` wrote.
pub fn fx_chromium(executable: &Path) -> Fx {
    let (root, exec) = if cfg!(target_os = "macos") {
        let app =
            executable.parent().and_then(Path::parent).and_then(Path::parent).expect("<app>/Contents/MacOS/<name>");
        (app.to_path_buf(), format!("Contents/MacOS/{}", executable.file_name().unwrap().to_string_lossy()))
    } else {
        (executable.parent().unwrap().to_path_buf(), executable.file_name().unwrap().to_string_lossy().into_owned())
    };
    let id_file = if cfg!(target_os = "macos") {
        root.join("Contents/Resources/axio-build-id")
    } else {
        root.join("axio-build-id")
    };
    let build_id = fs::read_to_string(&id_file).expect("the host's build id").trim().to_owned();
    let arguments = ["--profile", "{profile}", "--test-map-hosts", "--test-mock-keychain"];
    // As the product shell: the default tree and confinement (Linux: a cgroup and the
    // launcher's namespaces, or no host; Chromium's own sandbox runs inside them).
    // AXIO_DEV_TREE=fallback: the development policies (namespaces where they can be had,
    // else none; never Landlock, which Chromium's zygote sandbox does not run under).
    let policies = if std::env::var("AXIO_DEV_TREE").is_ok_and(|v| v == "fallback") {
        SupervisorConfig {
            tree: native_engine::TreePolicy::Cgroup,
            confine: native_engine::Confine::NamespacesOrOff,
            ..SupervisorConfig::default()
        }
    } else {
        SupervisorConfig::default()
    };
    let policies = SupervisorConfig { hello_deadline: Duration::from_secs(10), ..policies };
    fx_pin("chromium", &build_id, Presentation::Frames, &root, &exec, &arguments, policies)
}

fn fx_exec(presentation: Presentation, root: &Path, exec: &str, arguments: &[&str]) -> Fx {
    let policies = SupervisorConfig {
        hello_deadline: Duration::from_millis(3000),
        // The development tree policies (cgroup or fallback; namespaces, Landlock or none).
        tree: native_engine::TreePolicy::Cgroup,
        confine: native_engine::Confine::Best,
        ..SupervisorConfig::default()
    };
    fx_pin("fake", "fake-1", presentation, root, exec, arguments, policies)
}

/// `policies`: the supervisor's deadlines, tree and confinement (test hosts and surface
/// channels are always on).
fn fx_pin(
    engine: &str,
    build_id: &str,
    presentation: Presentation,
    root: &Path,
    exec: &str,
    arguments: &[&str],
    policies: SupervisorConfig,
) -> Fx {
    let dir = scratch("compositor");
    let pin = dir.join("pin.json");
    write_pin(
        &pin,
        engine,
        Variant::Test,
        build_id,
        &[root.to_path_buf()],
        (0, exec),
        arguments,
        &[],
        &ProfileFiles { remove: vec![], write: Default::default() },
    )
    .unwrap();
    let log = dir.join("host.log");
    let config = ShellConfig {
        supervisor: SupervisorConfig { allow_test_hosts: true, surface_channels: true, ..policies },
        ..ShellConfig::default()
    };
    let mut shell = Shell::new(config);
    shell.configure_slot(
        SlotKey { engine: engine.into(), identity: 1 },
        HostSpec { pin, profile: dir.join("profile"), require_sandbox: false, presentation, log: Some(log.clone()) },
    );
    let c = Compositor::new(backend(), Config { geometry: GEOMETRY, ..Config::default() }, &mut shell);
    Fx { shell, c, log, seen: Vec::new(), frames: Vec::new(), pixels: true }
}

/// Linux: the software compositor (reads shm frames). macOS: the CALayer tree rendered
/// offscreen with CARenderer (IOSurface frames as layer contents).
pub fn backend() -> Box<dyn native_compositor::Backend> {
    #[cfg(target_os = "macos")]
    return Box::new(native_compositor::mac::CaLayer::new(&GEOMETRY, true).expect("CALayer offscreen backend"));
    #[cfg(not(target_os = "macos"))]
    return Box::new(native_compositor::headless::SoftHeadless::new(&GEOMETRY));
}

/// Writes `image` as a binary PPM (for looking at a failing refresh).
pub fn dump(image: &Image, path: &Path) {
    let mut out = format!("P6\n{} {}\n255\n", image.width, image.height).into_bytes();
    for px in &image.pixels {
        out.extend_from_slice(&[(px >> 16) as u8, (px >> 8) as u8, *px as u8]);
    }
    let _ = fs::write(path, out);
}

pub(crate) fn center(image: &Image) -> u32 {
    let p = |v: u32| GEOMETRY.physical(v);
    let content = GEOMETRY.content();
    image.at(p(content.x + content.width / 2), p(content.y + content.height / 2))
}

pub(crate) fn decode(image: &Image) -> (Option<usize>, Vec<(u64, u64)>, bool) {
    let p = |v: u32| GEOMETRY.physical(v);
    let (cx, cy, cs) = native_compositor::scene::CHIP;
    let tag = decode_tag(image.at(p(cx + cs / 2), p(cy + cs / 2)));
    let content = GEOMETRY.content();
    let mut frames = Vec::new();
    for y in (p(content.y)..p(content.y + content.height)).step_by(7) {
        for x in (p(content.x)..p(content.x + content.width)).step_by(7) {
            if let Some(f) = decode_frame_pixel(image.at(x, y)) {
                if !frames.contains(&f) {
                    frames.push(f);
                }
            }
        }
    }
    let cover = is_cover(image.at(p(content.x + content.width / 2), p(content.y + content.height / 2)));
    (tag, frames, cover)
}

impl Fx {
    pub fn tab(&self, tab: TabId) -> &Tab {
        self.shell.tab(tab).unwrap()
    }

    pub fn target(&self, tab: TabId) -> u64 {
        self.tab(tab).binding.unwrap().target
    }

    /// One refresh: the compositor's frame, then its own output read back and checked
    /// against the shell's record of the selected tab.
    pub fn step(&mut self) {
        let events = self.c.frame(&mut self.shell);
        self.seen.extend(events);
        let report = self.c.last_report().unwrap().clone();
        let image = self.c.readback().unwrap();
        if let Ok(path) = std::env::var("AXC_DUMP") {
            dump(&image, Path::new(&path));
        }
        let (tag, frames, cover) = decode(&image);
        let center = center(&image);
        let tab = report.selected.and_then(|id| self.shell.tab(id));
        let seen = Seen {
            report,
            tag,
            frames,
            cover,
            center,
            url: tab.map(|t| t.nav.url().to_owned()).unwrap_or_default(),
            origin: tab.map(|t| t.nav.origin().to_owned()).unwrap_or_default(),
            target: tab.and_then(|t| t.binding).map(|b| b.target),
            committed: tab.map_or(0, |t| t.nav.host_generation()),
        };
        check(&seen, self.pixels);
        self.frames.push(seen);
    }

    /// Refreshes until `done` holds. Panics after `secs`.
    #[track_caller]
    pub fn until_for<T>(&mut self, secs: u64, mut done: impl FnMut(&Fx) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            self.step();
            if let Some(value) = done(self) {
                return value;
            }
            if Instant::now() >= end {
                let tabs: Vec<_> = self
                    .shell
                    .tabs()
                    .map(|t| (t.id, t.binding, t.cover.covered(), t.panel.clone(), t.nav.host_generation()))
                    .collect();
                panic!(
                    "timed out; events: {:?}\nerrors: {:?}\nlast: {:?}\ntabs: {:?}\nstats: {:?}\nhost log tail: {:?}",
                    self.seen,
                    self.c.errors(),
                    self.frames.last(),
                    tabs,
                    self.c.stats(),
                    self.log().iter().rev().take(25).collect::<Vec<_>>()
                );
            }
            self.c.wait(Duration::from_millis(4));
            self.shell.wait(Duration::from_millis(4));
        }
    }

    #[track_caller]
    pub fn until<T>(&mut self, done: impl FnMut(&Fx) -> Option<T>) -> T {
        self.until_for(5, done)
    }

    pub fn run_for(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.step();
            self.c.wait(Duration::from_millis(4));
            self.shell.wait(Duration::from_millis(4));
        }
    }

    pub fn open(&mut self, url: &str, select: bool) -> TabId {
        let tab = self.shell.open_tab(slot(), url, NavCause::User, select).unwrap();
        if select {
            self.c.select(&mut self.shell, tab);
        }
        self.until(|f| (f.tab(tab).nav.generation() >= 1).then_some(()));
        tab
    }

    /// Until `tab` (selected) is uncovered on screen showing a frame of its committed
    /// document.
    #[track_caller]
    pub fn shown(&mut self, tab: TabId) {
        self.until(|f| {
            let last = f.frames.last()?;
            (last.report.selected == Some(tab) && !last.report.covered && !f.tab(tab).cover.covered()).then_some(())
        });
    }

    /// Ticks the shell alone (no compositor refresh) for `time`.
    pub fn shell_only(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            let events = self.shell.tick();
            self.seen.extend(events);
            self.shell.wait(Duration::from_millis(5));
        }
    }

    /// Commands the host read, in order.
    pub fn commands(&self) -> Vec<Value> {
        self.log().into_iter().filter_map(|l| l.get("cmd").cloned()).collect()
    }

    /// The host of `tab` sends `event` (a JSON event line) as it is.
    pub fn raw(&mut self, tab: TabId, event: Value) {
        self.shell.test_command(tab, Command::Test(json!({"raw": event.to_string()})));
    }

    /// The host of `tab` publishes `context_id` as the target's remote layer.
    pub fn layer(&mut self, tab: TabId, context_id: u32) {
        let target = self.target(tab);
        self.raw(
            tab,
            json!({"event": "layer", "target": target, "context_id": context_id, "w": 300.0, "h": 160.0, "scale": 1.0}),
        );
    }

    /// The commands the host read, by name.
    pub fn names(&self) -> Vec<String> {
        self.commands().iter().filter_map(|c| c["cmd"].as_str().map(str::to_owned)).collect()
    }

    pub fn surface(&mut self, tab: TabId, mode: Value) {
        self.shell.test_command(tab, Command::Test(json!({"surface": mode})));
    }

    pub fn log(&self) -> Vec<Value> {
        fs::read_to_string(&self.log).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }
}

/// The invariants every refresh must hold (I3, contract §7.2, §16).
#[track_caller]
pub fn check(seen: &Seen, pixels: bool) {
    let r = &seen.report;
    // The address line is the shell's record.
    assert_eq!(r.address, seen.url, "address line is not the shell's record");
    // The scene's content frame is of the committed document of the current binding.
    if let Some((target, _, generation)) = r.content {
        assert_eq!(Some(target), seen.target, "a frame of another binding in the scene: {seen:?}");
        assert_eq!(generation, (seen.committed, seen.committed), "a frame of another document in the scene: {seen:?}");
    }
    if let Some((target, _, generation)) = r.popup {
        assert_eq!(Some(target), seen.target, "a popup of another binding in the scene: {seen:?}");
        assert_eq!(generation, (seen.committed, seen.committed), "a popup of another document in the scene: {seen:?}");
    }
    if !pixels {
        return;
    }
    if !seen.origin.is_empty() {
        let expect = TAGS.iter().position(|t| *t == origin_tag(&seen.origin));
        assert_eq!(seen.tag, expect, "chip is not the shell's origin: {seen:?}");
    }
    // No pixel of another document (or another binding) under this address.
    for (target, gen) in &seen.frames {
        let ok = seen.target.is_some_and(|t| t % 6 == *target) && seen.committed % 8 == *gen;
        assert!(
            ok,
            "pixel of target%6={target} gen%8={gen} under {} (target {:?}, gen {}): {seen:?}",
            seen.url, seen.target, seen.committed
        );
    }
    if r.covered {
        assert!(seen.cover, "the report says covered, the image does not: {seen:?}");
    }
}
