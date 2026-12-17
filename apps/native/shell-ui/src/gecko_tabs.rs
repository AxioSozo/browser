//! Offline library gates. Only the confined product can drive the separate AppKit test window.
use super::*;
use std::time::{Duration, Instant};
use crate::fixtures::Fixtures;

// Only the main-thread peer harness bakes in the digest of this run's
// memory-only companion. No arbitrary second host and no soft/test pins.
fn paired_window(cfg: &EngineConfig) -> bool {
    let Some(expected) = option_env!("AXIO_OFFLINE_WEBKIT_DIGEST") else { return false };
    let [Host::WebKitMac { build, build_id }] = &cfg.extra[..] else { return false };
    let Some(root) = cfg.work.parent() else { return false };
    let Host::GeckoLab { manifest } = &cfg.host else { return false };
    let contents = root.join("AxioGeckoLab.app/Contents");
    let packaged = build == &contents.join("Resources/companion")
        && manifest == &contents.join("Resources/pin.json")
        && std::env::current_exe().is_ok_and(|v| v == contents.join("MacOS/AxioGeckoLab"));
    let dir = build.join("product");
    let exe = dir.join("axio_wk_host");
    !cfg.soft && cfg!(debug_assertions) && option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some()
        && option_env!("AXIO_OFFLINE_LAB_ROOT").is_some_and(|lab| root.parent() == Some(Path::new(lab)))
        && root.file_name().and_then(|v| v.to_str()).is_some_and(|s| s.starts_with("window-"))
        && cfg.work == root.join(format!("gate-{}", std::process::id()))
        && cfg.work.canonicalize().is_ok_and(|v| v == cfg.work)
        && (build == &root.join("companion") || packaged) && build_id == "webkit-local-peer-memory"
        && exe.canonicalize().is_ok_and(|v| v == exe)
        && std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some_and(|e| e.is_ok()) && d.next().is_none())
        && native_engine::pin::file_digest(&exe).is_ok_and(|d| d == expected)
}

// In addition to write_pin's product checks. Never attach the receiver-only test pin
// to an AppKit view. A window test always creates its own empty work directory and
// opens its fixed fixtures explicitly, after the supervisor is configured.
pub(super) fn window_product(meta: &serde_json::Value, cfg: &EngineConfig) -> bool {
    cfg.pages.is_empty() && cfg.content == (900, 640) && cfg.scale_120 == 120
        && cfg.loopback_port == Some(18080) && (cfg.extra.is_empty() || paired_window(cfg))
        && meta["variant"] == "product" && meta["engine"] == "gecko"
        && meta["profile"] == serde_json::json!({"remove":["prefs.js","user.js"],"write":{}})
        && meta["environment"] == serde_json::json!({
            "GECKO_HOST_CONTENT_IOSURFACE":"0", "GECKO_HOST_SPARE":"0",
            "MOZ_DISABLE_NONLOCAL_CONNECTIONS":"1", "MOZ_HEADLESS":"1",
            "MOZ_HEADLESS_HEIGHT":"4096", "MOZ_HEADLESS_WIDTH":"4096"
        })
}

#[test]
fn native_window_accepts_only_the_offline_product_invocation() {
    // Exercise the same pin-copy gate as Engine::start without starting a process.
    let work = std::env::temp_dir().join(format!("gecko-window-pin-{}", std::process::id()));
    std::fs::create_dir(&work).unwrap();
    let manifest = work.join("synthetic.json");
    let pin = work.join("copy.json");
    let host = Host::GeckoLab { manifest: manifest.clone() };
    let cfg = EngineConfig {
        host: host.clone(), work: work.clone(), extra: vec![], content: (900, 640), scale_120: 120,
        pages: vec![], search_template: String::new(), loopback_port: Some(18080), soft: false,
    };
    let meta = serde_json::json!({
        "variant":"product", "engine":"gecko", "executable":{"path":"gecko-confined","root":1},
        "arguments":["{root0}/Contents/MacOS/firefox","-app","{root1}/application.ini","-no-remote",
                     "-profile","{profile}","-chrome","chrome://gecko-host/content/controller.xhtml"],
        "profile":{"remove":["prefs.js","user.js"],"write":{}},
        "environment":{"GECKO_HOST_CONTENT_IOSURFACE":"0","GECKO_HOST_SPARE":"0",
                       "MOZ_DISABLE_NONLOCAL_CONNECTIONS":"1","MOZ_HEADLESS":"1",
                       "MOZ_HEADLESS_HEIGHT":"4096","MOZ_HEADLESS_WIDTH":"4096"}
    });
    let copy = |data: &serde_json::Value, cfg: &EngineConfig| {
        std::fs::write(&manifest, serde_json::to_vec(data).unwrap()).unwrap();
        host.write_pin(&pin, &work, "", cfg)
    };
    let mut direct = meta.clone();
    direct["variant"] = "test".into();
    direct["arguments"].as_array_mut().unwrap().remove(0);
    assert!(copy(&direct, &cfg).is_err());
    for (field, value) in [
        ("/environment/MOZ_DISABLE_NONLOCAL_CONNECTIONS", "0"),
        ("/environment/MOZ_HEADLESS", "0"), ("/arguments/5", "fixed"),
        ("/executable/path", "other"), ("/profile/remove/1", "other"),
    ] {
        let mut bad = meta.clone();
        *bad.pointer_mut(field).unwrap() = value.into();
        assert!(copy(&bad, &cfg).is_err(), "{field}");
    }
    let mut changed = meta.clone();
    changed["environment"]["OTHER"] = "unexpected".into();
    assert!(copy(&changed, &cfg).is_err());
    for bad in [
        EngineConfig { pages: vec!["https://a.test/".into()], ..cfg.clone() },
        EngineConfig { loopback_port: None, ..cfg.clone() },
        EngineConfig { extra: vec![host.clone()], ..cfg.clone() },
        EngineConfig { extra: vec![Host::WebKitMac {
            build: work.join("companion"), build_id: "webkit-local-peer-memory".into(),
        }], ..cfg.clone() },
    ] {
        assert!(copy(&meta, &bad).is_err());
    }
    assert!(!pin.exists());
    // Frames, kernel verification required, no test-host permissions.
    assert!(matches!(copy(&meta, &cfg), Ok((Presentation::Frames, true, false))));
    assert_eq!(std::fs::read(&pin).unwrap(), std::fs::read(&manifest).unwrap());
    std::fs::remove_file(pin).unwrap();
    std::fs::remove_file(manifest).unwrap();
    std::fs::remove_dir(work).unwrap();
}

// Allow only the staged controller invocation. Additional Firefox profile
// switches must never redirect a gate to a user's normal browser session.
pub(super) fn isolated_arguments(args: &serde_json::Value, product: bool) -> bool {
    let Some(args) = args.as_array() else { return false };
    let expected = [
        "{root0}/Contents/MacOS/firefox", "-app", "{root1}/application.ini",
        "-no-remote", "-profile", "{profile}", "-chrome", "chrome://gecko-host/content/controller.xhtml"
    ];
    // Only the product wrapper takes the path to Firefox as its first argument.
    let offset = if product { 0 } else { 1 };
    args.iter().map(|arg| arg.as_str()).eq(expected[offset..].iter().copied().map(Some))
}

#[test]
fn gate_requires_synthetic_profile() {
    let mut args = serde_json::json!([
        "{root0}/Contents/MacOS/firefox", "-app", "{root1}/application.ini",
        "-no-remote", "-profile", "{profile}", "-chrome", "chrome://gecko-host/content/controller.xhtml"
    ]);
    assert!(isolated_arguments(&args, true));
    let direct = serde_json::Value::from(args.as_array().unwrap()[1..].to_vec());
    assert!(isolated_arguments(&direct, false));
    assert!(!isolated_arguments(&direct, true));
    assert!(!isolated_arguments(&args, false));
    args[5] = "fixed".into();
    assert!(!isolated_arguments(&args, true));
    args[5] = "{profile}".into();
    args.as_array_mut().unwrap().push("-P".into());
    assert!(!isolated_arguments(&args, true));
}

struct Observation {
    start: Instant,
    helpers: std::collections::BTreeSet<i32>,
}

impl Observation {
    fn new() -> Self {
        Self { start: Instant::now(), helpers: Default::default() }
    }
}

fn one_fetch(url: &str) {
    let requests = crate::fixtures::requests();
    let mut matches = requests.iter().filter(|r| format!("http://{}{}", r.host, r.path) == url);
    let hit = matches.next().expect("missing fixture request");
    assert_eq!(crate::fixtures::engine_of(&hit.user_agent, &hit.ch_ua), "gecko");
    assert!(matches.next().is_none(), "unexpected repeated document request");
}

// Only logs produced by this test in its newly-created directory. Never
// dump the full log, which may contain paths or machine-specific details.
fn product_startup(log: &str) -> (bool, usize) {
    let confined = log.lines().any(|l| l == "Gecko parent sandbox installed before hello");
    let failures = log.lines().filter(|l| l.contains("sandbox initialization failed:")).count();
    (confined, failures)
}

#[test]
fn parent_start_is_not_helper_acceptance() {
    let parent = "Gecko parent sandbox installed before hello";
    assert_eq!(product_startup("HostReady"), (false, 0));
    assert_eq!(product_startup(parent), (true, 0));
    let failure = "sandbox initialization failed: Operation not permitted";
    assert_eq!(product_startup(&format!("{parent}\n{failure}\n{failure}")), (true, 2));
}

// Observe only the children of a host in this one-test supervisor. Do
// not log executable paths or read argv, profiles or any data from a web process. A positive
// result proves a policy is already present, not which policy it is.
fn sample_helpers(engine: &Engine, seen: &mut std::collections::BTreeSet<i32>, start: Instant) {
    let supervisor = engine.browser().shell().supervisor();
    for host in supervisor.hosts() {
        let Some(pid) = supervisor.host_pid(host) else { continue };
        let parent = native_engine::sys::sandbox_check(pid, None, None);
        for child in native_engine::sys::child_pids(pid) {
            if seen.contains(&child) { continue; }
            let mut path = [0u8; 4096];
            // SAFETY: libproc writes at most path.len() bytes to this stack buffer.
            let n = unsafe { libc::proc_pidpath(child, path.as_mut_ptr().cast(), path.len() as u32) };
            if n <= 0 { continue; }
            let bin = &path[..n as usize];
            let role = if bin.ends_with(b"/plugin-container.app/Contents/MacOS/plugin-container") {
                "plugin-container"
            } else if bin.ends_with(b"/gpu-helper.app/Contents/MacOS/Nightly GPU Helper") {
                "gpu"
            } else if bin.ends_with(b"/media-plugin-helper.app/Contents/MacOS/Nightly Media Plugin Helper") {
                "media"
            } else { continue };
            let confined = native_engine::sys::sandbox_check(child, None, None);
            if !matches!(confined, Some(0 | 1)) { continue; }
            seen.insert(child);
            eprintln!("gecko +{}ms first observation role={role} parent={parent:?} child={confined:?}",
                start.elapsed().as_millis());
        }
    }
}

fn expect_frame(run: &mut Observation, engine: &mut Engine, id: TabId, url: &str, rgb: u32) {
    let start = Instant::now();
    let end = start + Duration::from_secs(18);
    let mut previous = None;
    let mut inspect_log = start;
    loop {
        engine.tick();
        sample_helpers(engine, &mut run.helpers, run.start);
        let tab = engine.browser().tab(id).expect("Gecko target disappeared");
        assert_eq!(tab.slot.engine, "gecko");
        let state = (
            engine.events.iter().any(|e| e.starts_with("Shell(HostReady")),
            tab.binding.is_some(),
            tab.nav.generation(),
            tab.nav.url() == url,
            tab.panel.is_some(),
        );
        if previous != Some(state) {
            eprintln!("gecko +{}ms ready={} bound={} generation={} expected_url={} panel={}",
                run.start.elapsed().as_millis(), state.0, state.1, state.2, state.3, state.4);
            previous = Some(state);
        }
        if !state.1 && state.4 {
            panic!("Gecko fixture lost its binding with panel {:?}", tab.panel);
        }
        // A rejected helper cannot pass this gate. End the isolated run
        // promptly instead of letting the host keep trying until the deadline.
        if Instant::now() >= inspect_log {
            inspect_log = Instant::now() + Duration::from_millis(100);
            if let Ok(log) = std::fs::read_to_string(engine.host_log()) {
                let (confined, failures) = product_startup(&log);
                assert_eq!(failures, 0, "Gecko helper initialization failed, parent_confined={confined}");
            }
        }
        let Content::Image(shared) = engine.content() else { panic!("expected software compositor") };
        if let Some((txn, image)) = shared.latest.lock().unwrap().as_ref() {
            shared.painted.fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
            let pixels = *shared.sample.lock().unwrap();
            let tab = engine.browser().tab(id).unwrap();
            let shown = engine.compositor().last_report().unwrap();
            if shown.selected == Some(id) && !shown.covered && shown.address == url
                && pixels.is_some_and(|p| p[..4] == [rgb, rgb, 0xdddddd, 0xfbfbfa]) {
                assert_eq!(tab.slot.engine, "gecko");
                assert_eq!(engine.visible_engine(), Some("Gecko"));
                assert_eq!(tab.nav.url(), url);
                assert!(tab.nav.generation() > 0);
                assert!(engine.errors().is_empty());
                println!("engine=gecko tab={} generation={} size={}x{} verified_header={rgb:06x} address={url}", id.0,
                    tab.nav.generation(), image.width, image.height);
                return;
            }
        }
        if Instant::now() >= end {
            let log = std::fs::read_to_string(engine.host_log()).expect("missing test host log");
            let (confined, failures) = product_startup(&log);
            panic!("missing Gecko frame for {id:?}, parent_confined={confined} sandbox_init_failures={failures} errors={}",
                engine.errors().len());
        }
        engine.browser_mut().wait(Duration::from_millis(8));
    }
}

#[test]
#[ignore = "requires a staged loopback-only Gecko test pin on macOS"]
fn gecko_tabs_render_and_switch() {
    let manifest = PathBuf::from(std::env::var_os("AXIO_GECKO_LAB").expect("AXIO_GECKO_LAB"));
    let work = manifest.parent().unwrap().join(format!("tab-test-{}", std::process::id()));
    std::fs::create_dir(&work).unwrap();
    let server = Fixtures::start().unwrap();
    let mut run = Observation::new();
    let mut engine = Engine::start(&EngineConfig {
        host: Host::GeckoLab { manifest }, work, extra: vec![], content: (900, 640), scale_120: 120,
        pages: vec![], search_template: server.search_template(), loopback_port: Some(server.port), soft: true,
    }).unwrap();
    assert_eq!(engine.engines(), vec!["gecko"]);
    let a = server.url("alice");
    let b = server.url("bob");
    let first = engine.open_in("gecko", &a, true).unwrap();
    expect_frame(&mut run, &mut engine, first, &a, 0x5b8a72);
    let second = engine.open_in("gecko", &b, true).unwrap();
    expect_frame(&mut run, &mut engine, second, &b, 0xc2954a);
    engine.select(first).unwrap();
    expect_frame(&mut run, &mut engine, first, &a, 0x5b8a72);
    assert!(engine.open_in("webkit", &a, true).is_err());
    assert_eq!(engine.browser().visible(), Some(first));
    assert_eq!(engine.tabs().len(), 2);
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Motion {
    pub document: u32,
    pub counter: u64,
    pub frames: u64,
    pub hidden: u64,
}

impl Motion {
    // Title and surface arrive independently. Only accept pairs that agree
    // on all eight painted bits and the static orientation and page markers.
    fn read(title: &str, pixels: &[u32; 19]) -> Option<Self> {
        Self::read_page(title, pixels, 'A', 'N')
    }

    pub fn read_page(title: &str, pixels: &[u32; 19], page: char, arrival: char) -> Option<Self> {
        Self::matching_pixels(title, pixels, page, arrival).filter(|sample| sample.frames > 0)
    }

    // The title can still report zero animation frames while the very
    // first image is already valid. It can time pixels, never motion.
    fn matching_pixels(title: &str, pixels: &[u32; 19], page: char, arrival: char) -> Option<Self> {
        let marker = match page { 'A' => 0xff00ff, 'B' => 0x00ffff, _ => return None };
        if !matches!(arrival, 'N' | 'B' | 'P') { return None; }
        if pixels[4..8] != [0xff0000, 0x00ff00, 0x0000ff, marker] { return None; }
        let sample = Self::parse_title(title, page, arrival)?;
        if pixels[8] != pixels[9] { return None; }
        for (bit, pixel) in pixels[9..17].iter().enumerate() {
            let white = sample.counter & (1 << bit) != 0;
            if *pixel != (if white { 0xffffff } else { 0 }) { return None; }
        }
        Some(sample)
    }

    // For remote layers we can observe the view and the live title separately.
    // This alone is never pixel evidence.
    pub fn from_live_title(title: &str, page: char, arrival: char) -> Option<Self> {
        Self::parse_title(title, page, arrival).filter(|sample| sample.frames > 0)
    }

    fn parse_title(title: &str, page: char, arrival: char) -> Option<Self> {
        let mut fields = title.split_ascii_whitespace();
        if fields.next()? != "AXF1" { return None; }
        let field = |key| fields.clone().find_map(|s| s.strip_prefix(key));
        if field("p=")? != page.to_string() || field("n=")? != arrival.to_string() || field("v=")? != "1" {
            return None;
        }
        let doc = field("d=")?;
        if doc.len() != 8 || !doc.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        let sample = Self {
            document: u32::from_str_radix(doc, 16).ok()?,
            counter: field("c=")?.parse().ok()?,
            frames: field("g=")?.parse().ok()?,
            hidden: field("x=")?.parse().ok()?,
        };
        if sample.document == 0 { return None; }
        Some(sample)
    }

    pub fn advances(self, previous: Self) -> bool {
        self.document == previous.document && self.counter > previous.counter
            && self.frames > previous.frames && self.counter % 2 != previous.counter % 2
    }
}

#[test]
fn live_fixture_rejects_stale_frames_and_reload() {
    let title = "AXF1 p=A d=1234abcd c=257 g=712 n=N s=0 x=1 v=1 f=0 m=0 h=2";
    let mut pixels = [0; 19];
    pixels[4..10].copy_from_slice(&[0xff0000, 0x00ff00, 0x0000ff, 0xff00ff, 0xffffff, 0xffffff]);
    let first = Motion::read(title, &pixels).unwrap();
    let before_animation = title.replace("g=712", "g=0");
    assert!(Motion::matching_pixels(&before_animation, &pixels, 'A', 'N').is_some());
    assert!(Motion::read(&before_animation, &pixels).is_none());
    assert!(Motion::from_live_title(&before_animation, 'A', 'N').is_none());
    assert!(!first.advances(first));
    for (from, to) in [("n=N", "n=R"), ("n=N", "n=P"), ("v=1", "v=0"), ("c=257", "c=259"),
                       ("1234abcd", "00000000"), ("p=A", "p=B")] {
        assert!(Motion::read(&title.replace(from, to), &pixels).is_none());
    }
    pixels[8..11].copy_from_slice(&[0, 0, 0xffffff]);
    assert!(Motion::read(title, &pixels).is_none());
    let next = Motion::read(&title.replace("257", "258").replace("712", "730"), &pixels).unwrap();
    assert!(next.advances(first));
    assert!(!Motion { document: 1, ..next }.advances(first));
    assert!(!Motion { frames: first.frames, ..next }.advances(first));
}

#[test]
fn live_fixture_reads_padded_mac_surfaces() {
    use native_surface::mach::{Surface, PIXEL_FORMAT_BGRA};
    use crate::content::sample_fixture_surface;

    // The test paints 40 CSS px tiles like the HTML, using the producer API.
    // Re-import each immutable picture as a receiver would, with row padding.
    for (scale, count) in [1usize, 2].into_iter()
        .flat_map(|scale| [0u64, 1, 0x55, 0xaa, 0xff, 256, 257].map(|count| (scale, count)))
    {
        let geometry = native_compositor::scene::Geometry { width: 900, height: 640, scale_120: 120 * scale as u32 };
        let size = geometry.physical_size();
        let surface = Surface::create(size.0, size.1, PIXEL_FORMAT_BGRA, false).unwrap();
        assert!(surface.bytes_per_row() > 900 * scale * 4);
        let shade = |bit: usize| if count & (1u64 << bit) != 0 { 0xffffffu32 } else { 0 };
        for bit in (0..8).rev() {
            surface.paint(0, 40 * scale * (bit + 1), 80 * scale, 0xff000000 | shade(bit));
        }
        let row = [0xff0000, 0x00ff00, 0x0000ff, 0xff00ff, shade(0), 0x00a000, 0xffff00];
        for (index, rgb) in row.into_iter().enumerate().rev() {
            surface.paint(0, 40 * scale * (index + 1), 40 * scale, 0xff000000 | rgb);
        }
        let receiver = Surface::from_port(surface.make_port()).unwrap();
        assert!(sample_fixture_surface(&receiver, (geometry.physical(600), size.1), &geometry).is_none());
        let pixels = sample_fixture_surface(&receiver, size, &geometry).unwrap();
        let title = format!("AXF1 p=A d=1234abcd c={count} g=10 n=N s=0 x=0 v=1 f=0 m=0 h=2");
        assert_eq!(Motion::read(&title, &pixels).unwrap().counter, count);
        assert!(!InputState::Typed.matches(&title, &pixels));
        assert!(!InputState::Empty.matches(&title, &pixels));
        let marked = title.replace("m=0", "m=1");
        assert!(!InputState::Typed.matches(&marked, &pixels));
        assert!(InputState::Restored.matches(&marked, &pixels));
        assert!(InputState::Typed.matches(&marked.replace("f=0", "f=i"), &pixels));
        let stale = title.replace(&format!("c={count} "), &format!("c={} ", count + 1));
        assert!(Motion::read(&stale, &pixels).is_none());
    }
}

#[derive(Clone, Copy, Debug)]
pub enum InputState {
    Empty,
    Focused,
    Typed,
    Restored,
}

impl InputState {
    pub fn matches(self, title: &str, pixels: &[u32; 19]) -> bool {
        let typed = matches!(self, Self::Typed | Self::Restored);
        let focus = matches!(self, Self::Focused | Self::Typed);
        let contains = |field| title.split_ascii_whitespace().any(|f| f == field);
        contains(if typed { "m=1" } else { "m=0" })
            && pixels[17] == if typed { 0x00a000 } else { 0x808080 }
            && (!focus || (contains("f=i") && pixels[18] == 0xffff00))
    }
}

fn press(engine: &mut Engine, id: TabId, key: &str, text: &str, modifiers: u32) {
    let code = hid_from_name(key);
    assert_ne!(code, 0);
    // The shell counts accepted commits. Page events name the host's document
    // generation instead (Gecko may already have drawn its initial document).
    let tab = engine.browser().tab(id).unwrap();
    let binding = tab.binding.expect("input requires a live host");
    let generation = tab.nav.host_generation();
    assert_ne!(generation, 0);
    for up in [false, true] {
        assert_eq!(engine.browser().visible(), Some(id));
        let current = engine.browser().tab(id).unwrap();
        assert_eq!(current.binding, Some(binding));
        assert_eq!(current.nav.host_generation(), generation);
        let sent = engine.page_key(PageKey { code, modifiers, text: text.into(), repeat: false, up });
        assert!(matches!(sent, Routed::Page { target, document_generation, .. }
            if target == binding.target && document_generation == generation),
            "input missed the live document: {sent:?}");
        engine.tick();
    }
}

/// Same target-checked synthetic input for the AppKit and software fixtures.
pub fn type_fixture_marker(engine: &mut Engine) {
    let tab = engine.browser().visible().expect("no fixture");
    let target = engine.browser().tab(tab).unwrap();
    assert_eq!(target.slot.engine, "gecko");
    assert_eq!(target.nav.url(), "http://motion.localhost:18080/fixture.html");
    for c in "AXF-SYNTH-7Q4".chars() {
        let modifiers = if c.is_ascii_uppercase() { native_compositor::input::MOD_SHIFT } else { 0 };
        press(engine, tab, &c.to_ascii_lowercase().to_string(), &c.to_string(), modifiers);
    }
}

// Never count page activity solely from a title, an address or a retained surface.
fn expect_motion(run: &mut Observation, engine: &mut Engine, id: TabId, url: &str, input: InputState) -> Motion {
    let end = Instant::now() + Duration::from_secs(8);
    let mut previous: Option<Motion> = None;
    let mut count = 0;
    loop {
        engine.tick();
        sample_helpers(engine, &mut run.helpers, run.start);
        assert!(engine.errors().is_empty(), "host error during live page check");
        let row = engine.tabs().into_iter().find(|t| t.id == id).expect("missing live tab");
        assert!(row.selected && row.engine == "gecko");
        let Content::Image(shared) = engine.content() else { panic!("expected software compositor") };
        if let Some((txn, _)) = shared.latest.lock().unwrap().as_ref() {
            shared.painted.fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
        }
        let shown = engine.compositor().last_report().is_some_and(|r|
            r.selected == Some(id) && !r.covered && r.address == url);
        if shown && !row.covered && engine.browser().tab(id).unwrap().nav.url() == url {
            let pixels = (*shared.sample.lock().unwrap()).filter(|p| input.matches(&row.title, p));
            if let Some(current) = pixels.and_then(|p| Motion::read(&row.title, &p)) {
                if let Some(last) = previous {
                    assert_eq!(current.document, last.document, "unexpected fresh document");
                    assert_eq!(current.hidden, last.hidden, "unexpected visibility change");
                }
                if previous.is_none_or(|last| current.advances(last)) {
                    count += 1;
                    previous = Some(current);
                    if count == 3 { return current; }
                }
            }
        }
        assert!(Instant::now() < end, "live page stopped after {count} matched frames waiting for {input:?}");
        engine.browser_mut().wait(Duration::from_millis(12));
    }
}

// Toolbar state must come from the current committed document. The
// previous generation's buttons are cleared on commit by native-shell.
fn expect_bounds(engine: &mut Engine, tab: TabId, expected: (bool, bool)) {
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        engine.tick();
        let target = engine.browser().tab(tab).expect("history target disappeared");
        assert_eq!(target.slot.engine, "gecko");
        assert_eq!(engine.browser().visible(), Some(tab));
        if target.history_bounds == Some(expected) && !target.loading {
            return;
        }
        assert!(Instant::now() < end, "expected history bounds {expected:?}, got {:?}", target.history_bounds);
        engine.browser_mut().wait(Duration::from_millis(10));
    }
}

fn product_fixture() -> (Fixtures, PathBuf, Engine) {
    let manifest = PathBuf::from(std::env::var_os("AXIO_GECKO_LAB").expect("AXIO_GECKO_LAB"));
    let pin: serde_json::Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    assert_eq!(pin["variant"], "product");
    let work = manifest.parent().unwrap().join(format!("gate-{}", std::process::id()));
    std::fs::create_dir(&work).unwrap();
    // The confined acceptance launcher permits only this loopback port.
    let server = Fixtures::start_on(18080).unwrap();
    let engine = Engine::start(&EngineConfig {
        host: Host::GeckoLab { manifest }, work: work.clone(), extra: vec![], content: (900, 640), scale_120: 120,
        pages: vec![], search_template: server.search_template(), loopback_port: Some(server.port), soft: true,
    }).unwrap();
    let copied: serde_json::Value = serde_json::from_slice(&std::fs::read(work.join("pin.json")).unwrap()).unwrap();
    assert!(copied == pin, "run manifest differs from staged manifest");
    (server, work, engine)
}

/// Run against the staged product host with its network limited to loopback.
/// Keep a failure explicit so the test cannot be mistaken for acceptance.
#[test]
#[ignore = "requires a staged macOS Gecko product pin, with nonlocal connections disabled"]
fn gecko_product_start_gate() {
    let (server, work, mut engine) = product_fixture();
    let mut run = Observation::new();
    let url = server.url("alice");
    let tab = engine.open_in("gecko", &url, true).unwrap();
    expect_frame(&mut run, &mut engine, tab, &url, 0x5b8a72);
    assert!(work.join("profile").symlink_metadata().unwrap().is_dir());
    one_fetch(&url);
    // A real page-to-page navigation must commit on the same Gecko tab.
    let first_generation = engine.browser().tab(tab).unwrap().nav.generation();
    let next = server.url("carol");
    engine.edit_address(&next);
    engine.submit_address().expect("second Gecko navigation");
    expect_frame(&mut run, &mut engine, tab, &next, 0x4a73a8);
    assert!(engine.browser().tab(tab).unwrap().nav.generation() > first_generation);
    one_fetch(&next);
    let before_switch = engine.browser().tab(tab).unwrap().nav.generation();
    let second_url = server.url("bob");
    let second = engine.open_in("gecko", &second_url, true).unwrap();
    expect_frame(&mut run, &mut engine, second, &second_url, 0xc2954a);
    one_fetch(&second_url);
    engine.select(tab).unwrap();
    expect_frame(&mut run, &mut engine, tab, &next, 0x4a73a8);
    assert_eq!(engine.engines(), vec!["gecko"]);
    assert_eq!(engine.browser().tab(tab).unwrap().nav.generation(), before_switch);
    one_fetch(&next);
    // A cached surface could pass the selection check. Require an uncached
    // request and a different page color on the original tab after switching.
    let probe = format!("{url}?probe=1");
    engine.edit_address(&probe);
    engine.submit_address().expect("Gecko navigation after switching back");
    expect_frame(&mut run, &mut engine, tab, &probe, 0x5b8a72);
    assert!(engine.browser().tab(tab).unwrap().nav.generation() > before_switch);
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        engine.tick();
        sample_helpers(&engine, &mut run.helpers, run.start);
        let log = std::fs::read_to_string(engine.host_log()).expect("missing product log");
        assert_eq!(product_startup(&log).1, 0, "delayed helper failure");
        engine.browser_mut().wait(Duration::from_millis(50));
    }
    assert!(!run.helpers.is_empty(), "no Gecko subprocess observed");
    assert!(engine.errors().is_empty());
    assert_eq!(engine.browser().visible(), Some(tab));
    assert_eq!(engine.browser().tab(tab).unwrap().nav.url(), probe);
    for document in [&url, &next, &second_url, &probe] {
        one_fetch(document);
    }
    // Restoring from the back/forward cache or a real history load is
    // valid here. Only the earlier switch must not issue another request.
    let other_generation = engine.browser().tab(second).unwrap().nav.generation();
    expect_bounds(&mut engine, tab, (true, false));
    for (back, expected, color) in [(true, &next, 0x4a73a8), (false, &probe, 0x5b8a72)] {
        let generation = engine.browser().tab(tab).unwrap().nav.generation();
        engine.history(back).expect("could not dispatch Gecko history");
        expect_frame(&mut run, &mut engine, tab, expected, color);
        assert!(engine.browser().tab(tab).unwrap().nav.generation() > generation);
        expect_bounds(&mut engine, tab, (true, back));
        let other = engine.browser().tab(second).unwrap();
        assert_eq!(other.nav.generation(), other_generation);
        assert_eq!(other.nav.url(), second_url);
    }
    one_fetch(&second_url);
    let motion = format!("{}fixture.html", server.url("motion"));
    engine.edit_address(&motion);
    engine.submit_address().expect("Gecko live page");
    engine.set_page_focus(true);
    let initial = expect_motion(&mut run, &mut engine, tab, &motion, InputState::Empty);
    press(&mut engine, tab, "tab", "", 0);
    let focused = expect_motion(&mut run, &mut engine, tab, &motion, InputState::Focused);
    assert_eq!(initial.document, focused.document);
    type_fixture_marker(&mut engine);
    let before = expect_motion(&mut run, &mut engine, tab, &motion, InputState::Typed);
    assert_eq!(before.document, initial.document);
    let generation = engine.browser().tab(tab).unwrap().nav.generation();
    engine.select(second).unwrap();
    expect_frame(&mut run, &mut engine, second, &second_url, 0xc2954a);
    engine.select(tab).unwrap();
    let after = expect_motion(&mut run, &mut engine, tab, &motion, InputState::Restored);
    assert_eq!(after.document, before.document, "switch replaced the live page");
    assert!(after.hidden > before.hidden, "page did not observe a tab switch");
    assert!(after.counter > before.counter && after.frames > before.frames);
    assert_eq!(engine.browser().tab(tab).unwrap().nav.generation(), generation);
    one_fetch(&motion);
    one_fetch(&second_url);
    // A surviving renderer must not mask failed helper initializations.
    let log = std::fs::read_to_string(engine.host_log()).expect("missing product log");
    assert_eq!(product_startup(&log), (true, 0), "Gecko startup checks failed");
    assert_eq!(engine.tabs().len(), 2);
}

fn fixture_event(engine: &Engine, kind: u32, x: f64, y: f64) -> content::ViewEvent {
    let route = engine.compositor().route(engine.browser().shell());
    assert!(route.is_some());
    content::ViewEvent {
        kind,
        mac_code: 0,
        modifiers: 0,
        button: 1,
        clicks: 1,
        selection: (0, 0),
        repeat: false,
        text: String::new(),
        x,
        y,
        dx: 0.,
        dy: 0.,
        precise: true,
        phase: 0,
        momentum: 0,
        route,
    }
}

#[path = "gecko_turnover.rs"]
mod turnover;
#[path = "gecko_restart.rs"]
mod restart;
pub use restart::first_gecko_lifetime_ended;
#[path = "gecko_ime.rs"]
mod ime;
pub use ime::{State as ImeState, read as read_ime};
#[path = "gecko_subframe.rs"]
mod subframe;
#[path = "gecko_zoom.rs"]
mod zoom;
pub use zoom::ZoomFrame;
