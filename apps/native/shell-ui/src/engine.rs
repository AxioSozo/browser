//! The browser behind the window: native-shell's `Browser` (tabs, address bar, history,
//! settings) over a real engine host, shown through native-compositor. The UI never
//! decides what is on screen: the compositor does, from the shell's navigation record
//! (I3), and the address bar shows `Browser::address()`, the same record.
//!
//! One refresh is [`Engine::tick`]: page-bound input from the content view (each event
//! routed against the tab and document it was aimed at), the compositor's frame (which ticks
//! the core once), the browser's bookkeeping on those events (`Browser::absorb`), then what
//! the view needs back (focus, secure entry, the caret, where it is on screen).

use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "macos")]
use native_compositor::input::Input;
use native_compositor::input::Routed;
use native_compositor::{Backend, Compositor, Config};
use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::Presentation;
use native_engine::supervisor::write_pin;
use native_engine::{Confine, HostSpec, SlotKey, SupervisorConfig, TreePolicy};
use native_shell::history::Histories;
use native_shell::omnibox::{Interpretation, Suggestion, SuggestionKind};
use native_shell::settings::{EngineChoice, SettingsStore};
use native_shell::{AddressView, Browser, BrowserError, BrowserEvent, NavCause, Shell, ShellConfig, ShellEvent, TabId};
use native_surface::wire::{Key, KeyKind};
#[cfg(target_os = "macos")]
use native_surface::wire::{
    Button, DeltaMode, ImeCancel, ImeCommit, ImeFinish, ImeSetComposition, Phase, Pointer, PointerKind, PointerType, TextMode,
    Wheel,
};

use crate::content::{self, Content};

/// Which engine host draws the pages.
#[derive(Clone, Debug)]
pub enum Host {
    /// Local library test only. No constructor, setting or flag in the shipped app.
    #[cfg(all(test, target_os = "macos"))]
    GeckoLab { manifest: PathBuf },
    /// Only the engine sealed inside this macOS Preview.
    #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
    GeckoMac,
    /// The M1 macOS WebKit host (`native/webkit-host/mac-remote`, `axio_wk_host`): system
    /// WKWebView in its own sandboxed process, shown through the remote layer (§17a).
    /// `build`: the output folder of its `build.sh` (uses `product/`).
    WebKitMac { build: PathBuf, build_id: String },
    /// The M1 Linux WPE host (`native/webkit-host/linux-v2`, `axio_wpe_host`): frames over
    /// engine-surface-v2 (udmabuf or memfd).
    WpeLinux { build: PathBuf, build_id: String },
    /// The Chromium host (`native/chromium-host/v2`, CEF 156): windowless, its frames as
    /// IOSurfaces over the Mach surface channel. Chromium's own sandbox confines its
    /// renderer, GPU and utility helpers; its browser process runs unsandboxed, as Chrome's
    /// does (the supervisor does not require a host sandbox for it). `app`: its
    /// `AxioChromiumHost.app` (the pin covers the whole bundle). `test`: its test build
    /// (every host name to 127.0.0.1, a mock keychain), for headless tests only.
    ChromiumMac { app: PathBuf, build_id: String, test: bool, store: crate::chromium_store::Store },
    /// native-engine's fake host (a test host: frames in solid colours, no web content).
    /// For headless tests and for machines without a web engine.
    Fake { binary: PathBuf },
    /// The fake host saying it is `engine` (tests of a window with two engines).
    FakeAs { binary: PathBuf, engine: &'static str },
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub host: Host,
    /// Scratch: pins, the synthetic profile, host logs, history.
    pub work: PathBuf,
    /// Content area, logical px, and the display scale in 1/120.
    pub content: (u32, u32),
    pub scale_120: u32,
    /// Opened in this order; the first is selected.
    pub pages: Vec<String>,
    /// The address bar's search template (a local fixture: no live provider). Empty: the
    /// browser's default search (the installed app).
    pub search_template: String,
    /// Loopback port the strict WebKit sandbox leaves open (the fixture server).
    pub loopback_port: Option<u16>,
    /// Use the software content path even on macOS (headless tests).
    pub soft: bool,
    /// More engines next to `host`, each with a slot, a pin and a profile of its own
    /// (`profile-<engine>`): nothing of one engine's profile is shared with another.
    pub extra: Vec<Host>,
}

/// Sentinel for the native start screen. Never sent to a host for a new tab.
pub const NEW_TAB_URL: &str = "about:blank";

/// The answer to [`Engine::close`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closed {
    /// The tab on screen after the close.
    pub selected: Option<TabId>,
    /// The new, empty tab opened because the closed one was the last.
    pub opened: Option<TabId>,
    /// The tab now on screen could not load (it shows covered, with its panel).
    pub failed: Option<String>,
}

/// One engine as Settings shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineInfo {
    /// The Settings option id (`engine:<name>`).
    pub option: &'static str,
    pub label: &'static str,
    /// New tabs open in it.
    pub default: bool,
    /// Why it cannot be chosen in this build (`None`: it can).
    pub unavailable: Option<&'static str>,
    /// The Settings option that reopens the tab on screen in it (`reopen:<name>`); `None`
    /// when it is unavailable or the tab on screen already runs in it.
    pub reopen: Option<&'static str>,
}

/// One engine this window runs.
#[derive(Clone, Debug)]
struct EngineSlot {
    name: &'static str,
    /// Its host takes `history` (Back/Forward). The WPE host has no such command yet.
    history: bool,
    page_zoom: bool,
    /// Its host's log.
    log: PathBuf,
}

/// One sidebar row, from the shell's record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabRow {
    pub id: TabId,
    /// The page's own title, as the record has it (tests and tools; never drawn as is).
    pub title: String,
    pub has_icon: bool,
    pub favicon_revision: u64,
    pub history_bounds: Option<(bool, bool)>,
    /// What the window shows and the screen reader reads for the tab: the title cleaned of
    /// control and bidi characters, or the host if the title is empty or reads as an address.
    pub name: String,
    /// Host of the committed origin (for the badge letter), empty before a commit.
    pub host: String,
    pub selected: bool,
    pub loading: bool,
    pub covered: bool,
    /// The engine the tab runs in (its slot's engine name).
    pub engine: String,
}

/// A key the page should get (from the content view on macOS, or the UI's page element).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageKey {
    /// W3C `code` as a USB HID usage (page 7), 0 if unknown.
    pub code: u32,
    pub modifiers: u32,
    pub text: String,
    /// The key's auto-repeat (GPUI's `is_held`): it goes only where its press went, like the
    /// content view's repeats (`unmatched_repeat`). Sent as a press, the repeats of a key held
    /// across a tab switch reached the new tab (on-screen run, 12 Dec: Ctrl-Tab put the
    /// keyboard on the GPUI page element for a moment, and 8 repeats went to the other page).
    pub repeat: bool,
    /// The key's release (it goes only where its press went; no text).
    pub up: bool,
}

/// What happened to a key or click meant for the page (for tests and the on-screen run).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageInput {
    pub what: String,
    pub routed: String,
    /// A key's W3C code as a HID usage (0 for other input and unknown keys).
    pub code: u32,
}

pub struct PageMenu {
    pub route: native_compositor::input::Route,
    pub point: (f32, f32),
    pub link: Option<String>,
    pub selection: bool,
    pub editable: bool,
}

/// One AppKit magnification gesture is bound to the displayed document.
/// Wheel events never enter this accumulator. Ignore noise and cancelled tails.
#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct Pinch {
    active: Option<(native_compositor::input::Route, f64)>,
}

#[cfg(any(target_os = "macos", test))]
impl Pinch {
    fn step(&mut self, route: Option<native_compositor::input::Route>, phase: u8, delta: f64)
        -> Option<native_engine::supervisor::PageZoom>
    {
        const STEP: f64 = 0.12;
        if phase == 2 { self.active = route.map(|r| (r, 0.)); }
        let (start, sum) = self.active.as_mut()?;
        if route != Some(*start) || !delta.is_finite() || !(2..=4).contains(&phase) {
            self.active = None;
            return None;
        }
        *sum += delta.clamp(-STEP, STEP);
        if sum.abs() < STEP { return None; }
        let up = *sum > 0.;
        *sum -= STEP.copysign(*sum);
        use native_engine::supervisor::PageZoom;
        Some(if up { PageZoom::In } else { PageZoom::Out })
    }
}

fn choose_pair(tabs: &[TabId], focus: TabId, preferred: Option<TabId>, eligible: impl Fn(TabId) -> bool) -> Option<[TabId; 2]> {
    let index = tabs.iter().position(|t| *t == focus)?;
    if !eligible(focus) { return None; }
    let partner = match preferred.filter(|t| *t != focus) {
        Some(id) => tabs.iter().position(|t| *t == id && eligible(id))?,
        None => (index + 1..tabs.len()).chain((0..index).rev()).find(|i| eligible(tabs[*i]))?,
    };
    Some([tabs[index.min(partner)], tabs[index.max(partner)]])
}

pub struct Engine {
    #[cfg(target_os = "macos")]
    pinch: Pinch,
    #[cfg(target_os = "macos")]
    dragging_divider: bool,
    // Preserve the actual pair's divider when a third tab temporarily takes over.
    split_width: Option<([TabId; 2], u32)>,
    pub(crate) stacked: bool,
    pub(crate) divider_menu: Option<(f32, f32)>,
    menu_press: Option<(native_compositor::input::Route, (f32, f32), std::time::Instant)>,
    pub page_menu: Option<PageMenu>,
    browser: Browser,
    compositor: Compositor,
    content: Content,
    pub page_inputs: Vec<PageInput>,
    pub events: Vec<String>,
    host_log: PathBuf,
    /// What bounds the host's process tree, as the supervisor said at the start.
    tree: String,
    /// The engines of this window, `host` first.
    engines: Vec<EngineSlot>,
    /// The engine new tabs open in (one of `engines`).
    default_engine: &'static str,
    /// The saved choice for new tabs names an engine this copy cannot run: said in Settings
    /// (new tabs open in `default_engine` meanwhile, and the saved choice is kept).
    default_note: Option<String>,
    /// The last failure to open a tab in an engine, by engine (Settings shows it).
    failures: Vec<(&'static str, String)>,
    #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
    reopen: Option<gecko_reopen::Pending>,
    /// What the window last drew from the record (address view, tab rows): a change of any
    /// of it is a change, with or without a `ShellEvent` (title, security, loading).
    shown: String,
    /// The application is active (macOS: from the content view; secure entry follows it).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    app_active: bool,
    scale_120: u32,
    /// The content size the compositor was last given (logical px).
    size: (u32, u32),
    /// The work folder: profile, history, settings.
    work: PathBuf,
    /// native-shell's `settings.json` in the work folder (search, default engine); `None` if
    /// it could not be read (then nothing is saved).
    store: Option<SettingsStore>,
    /// Development runs search the local fixture (not saved, not changeable).
    fixture_search: bool,
}

impl Host {
    /// The engine name the host's `hello` reports (the supervisor checks it).
    pub fn engine_name(&self) -> &'static str {
        match self {
            #[cfg(all(test, target_os = "macos"))]
            Host::GeckoLab { .. } => "gecko",
            #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
            Host::GeckoMac => "gecko",
            Host::WebKitMac { .. } | Host::WpeLinux { .. } => "webkit",
            Host::ChromiumMac { .. } => "chromium",
            Host::Fake { .. } => "fake",
            Host::FakeAs { engine, .. } => engine,
        }
    }

    /// Writes the host's pin. Returns (presentation, the supervisor requires its sandbox,
    /// it is a test host).
    fn write_pin(&self, pin: &Path, work: &Path, suffix: &str, cfg: &EngineConfig) -> Result<(Presentation, bool, bool), String> {
        let (w, h) = cfg.content;
        let files = ProfileFiles { remove: vec![], write: Default::default() };
        let pin_err = |e| format!("pin: {e:?}");
        match self {
            #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
            Host::GeckoMac => Ok((Presentation::Frames, true, false)),
            #[cfg(all(test, target_os = "macos"))]
            Host::GeckoLab { manifest } => {
                let bytes = std::fs::read(manifest).map_err(|e| e.to_string())?;
                let meta: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                if meta["variant"] == "product" && (meta["executable"]["path"] != "gecko-confined"
                    || meta["executable"]["root"] != 1 || cfg.loopback_port != Some(18080)) {
                    return Err("confined offline Gecko product launcher required".into());
                }
                if !gecko_tabs::isolated_arguments(&meta["arguments"], meta["variant"] == "product") {
                    return Err("isolated Gecko profile required".into());
                }
                if !cfg.soft && !gecko_tabs::window_product(&meta, cfg) {
                    return Err("native Gecko fixture window requires the confined offline product".into());
                }
                if (cfg.soft && !cfg.extra.is_empty()) || meta["engine"] != "gecko"
                    || !matches!(meta["variant"].as_str(), Some("test" | "product"))
                    || meta["environment"]["MOZ_DISABLE_NONLOCAL_CONNECTIONS"] != "1"
                    || meta["environment"]["MOZ_HEADLESS"] != "1" {
                    return Err("isolated local Gecko test pin required".into());
                }
                std::fs::write(pin, bytes).map_err(|e| e.to_string())?;
                // Only the original local test variant uses receiver policy.
                // A product candidate must pass the supervisor before any page is sent.
                let test = meta["variant"] == "test";
                Ok((Presentation::Frames, !test, test))
            }
            Host::WebKitMac { build, build_id } => {
                let mut args: Vec<String> = vec!["--profile".into(), "{profile}".into(), "--offscreen".into()];
                args.extend(["--view".into(), w.to_string(), h.to_string()]);
                if let Some(port) = cfg.loopback_port {
                    args.extend(["--sandbox-profile".into(), "strict".into(), "--loopback-port".into(), port.to_string()]);
                }
                let a: Vec<&str> = args.iter().map(String::as_str).collect();
                write_pin(pin, "webkit", Variant::Product, build_id, &[build.join("product")], (0, "axio_wk_host"), &a, &[], &files)
                    .map_err(pin_err)?;
                Ok((Presentation::RemoteLayer, true, false))
            }
            Host::WpeLinux { build, build_id } => {
                let args = ["--profile".to_owned(), "{profile}".into(), "--view".into(), w.to_string(), h.to_string()];
                let a: Vec<&str> = args.iter().map(String::as_str).collect();
                write_pin(pin, "webkit", Variant::Product, build_id, &[build.join("product")], (0, "axio_wpe_host"), &a, &[], &files)
                    .map_err(pin_err)?;
                Ok((Presentation::Frames, true, false))
            }
            Host::ChromiumMac { app, build_id, test, .. } => {
                // The product build takes `--profile` only (anything else ends it, exit 64).
                let (variant, args): (Variant, &[&str]) = if *test {
                    (Variant::Test, &["--profile", "{profile}", "--test-map-hosts", "--test-mock-keychain"])
                } else {
                    (Variant::Product, &["--profile", "{profile}"])
                };
                write_pin(pin, "chromium", variant, build_id, std::slice::from_ref(app), (0, "Contents/MacOS/AxioChromiumHost"), args, &[], &files)
                    .map_err(pin_err)?;
                Ok((Presentation::Frames, false, *test))
            }
            Host::Fake { binary } | Host::FakeAs { binary, .. } => {
                let root = work.join(format!("fake-root{suffix}"));
                std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
                // A restart reuses the work directory. Publish a complete new
                // executable instead of writing over the previously run one.
                let staged = root.join(format!(".staged-{}", std::process::id()));
                std::fs::File::create_new(&staged).map_err(|e| e.to_string())?;
                std::fs::copy(binary, &staged)
                    .and_then(|_| std::fs::rename(&staged, root.join("axio-fake-host")))
                    .map_err(|e| format!("fake host {}: {e}", binary.display()))?;
                let engine = self.engine_name();
                let a = ["--scenario", "good", "--heartbeat-ms", "200", "--presentation", "frames", "--engine", engine];
                write_pin(pin, engine, Variant::Test, "fake-1", std::slice::from_ref(&root), (0, "axio-fake-host"), &a, &[], &files)
                    .map_err(pin_err)?;
                Ok((Presentation::Frames, false, true))
            }
        }
    }
}

impl Engine {
    /// Starts the browser and its compositor. On macOS (not `soft`) the content view is
    /// created here, so this runs on the main thread.
    pub fn start(cfg: &EngineConfig) -> Result<Engine, String> {
        std::fs::create_dir_all(&cfg.work).map_err(|e| format!("work dir: {e}"))?;
        let work = std::fs::canonicalize(&cfg.work).map_err(|e| e.to_string())?;
        let (w, h) = cfg.content;
        // Linux, the product (WPE): a cgroup of its own and the launcher's namespaces (the
        // kernel refuses moves out of the cgroup, systemd is hidden, bubblewrap still works),
        // or the host does not start and the refusal says why. In a debug build only,
        // AXIO_DEV_TREE=fallback (a developer's ssh session, a machine without user
        // namespaces) allows the fallback and an unconfined host instead; a release build
        // reads no such variable (and native-engine ignores development policies there).
        // The line below and every Ready say which it got.
        let dev_fallback = cfg!(debug_assertions) && std::env::var("AXIO_DEV_TREE").is_ok_and(|v| v == "fallback");
        let (tree, confine) = match &cfg.host {
            Host::WpeLinux { .. } if !dev_fallback => (TreePolicy::RequireCgroup, Confine::Namespaces),
            Host::WpeLinux { .. } => (TreePolicy::Cgroup, Confine::NamespacesOrOff),
            #[cfg(all(test, target_os = "macos"))]
            Host::GeckoLab { .. } => (TreePolicy::RequireCgroup, Confine::Namespaces),
            #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
            Host::GeckoMac => (TreePolicy::RequireCgroup, Confine::Namespaces),
            Host::WebKitMac { .. } | Host::ChromiumMac { .. } => (TreePolicy::RequireCgroup, Confine::Namespaces),
            Host::Fake { .. } | Host::FakeAs { .. } => (TreePolicy::Cgroup, Confine::Best),
        };
        // One slot per engine: its own pin, log and profile folder. The first keeps the
        // names it always had (`pin.json`, `host.log`, `profile`), so a profile made before
        // the second engine stays the first engine's.
        let mut slots = Vec::new();
        let mut engines: Vec<EngineSlot> = Vec::new();
        let mut allow_test = false;
        for (i, host) in std::iter::once(&cfg.host).chain(cfg.extra.iter()).enumerate() {
            let name = host.engine_name();
            if engines.iter().any(|e| e.name == name) {
                return Err(format!("two {name} hosts"));
            }
            let suffix = match host {
                Host::ChromiumMac { store, .. } if i != 0 => store.suffix().to_owned(),
                _ if i == 0 => String::new(),
                _ => format!("-{name}"),
            };
            let pin = work.join(format!("pin{suffix}.json"));
            #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
            let pin = match host {
                Host::GeckoMac => native_engine::gecko_preview::manifest()?,
                _ => pin,
            };
            let log = work.join(format!("host{suffix}.log"));
            let (presentation, require_sandbox, test) = host.write_pin(&pin, &work, &suffix, cfg)?;
            allow_test |= test;
            slots.push((
                SlotKey { engine: name.into(), identity: 1 },
                HostSpec { pin, profile: work.join(format!("profile{suffix}")), require_sandbox, presentation, log: Some(log.clone()) },
            ));
            // A retained Chromium app has a strict command vocabulary. Only a
            // host explicitly built with page_zoom may receive that command.
            let page_zoom = match host {
                // The shell additionally requires a zoom_state for the
                // current document before sending anything to a Gecko pin.
                #[cfg(all(test, target_os = "macos"))]
                Host::GeckoLab { .. } => true,
                #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
                Host::GeckoMac => true,
                Host::WebKitMac { .. } => true,
                Host::ChromiumMac { app, build_id, .. } =>
                    std::fs::read_to_string(app.join("Contents/Resources/page-zoom-v1"))
                        .is_ok_and(|id| id.trim() == build_id),
                _ => false,
            };
            engines.push(EngineSlot { name, page_zoom, history: !matches!(host, Host::WpeLinux { .. }), log });
        }
        let config = ShellConfig {
            supervisor: SupervisorConfig {
                hello_deadline: Duration::from_secs(10),
                allow_test_hosts: allow_test,
                surface_channels: true,
                // Chosen here, not taken from the default (see above).
                tree,
                confine,
                ..SupervisorConfig::default()
            },
            ..ShellConfig::default()
        };
        let mut shell = Shell::new(config);
        let tree = shell.supervisor().tree_boundary();
        eprintln!("axio-shell-ui: engine host process tree: {tree}");
        for (slot, spec) in slots {
            shell.configure_slot(slot, spec);
        }
        let log = engines[0].log.clone();
        let geometry = content::geometry(w, h, cfg.scale_120);
        let (backend, content): (Box<dyn Backend>, Content) = Self::backend(&geometry, cfg.soft);
        let compositor = Compositor::new(backend, Config { geometry, ..Config::default() }, &mut shell);
        let store = match SettingsStore::load(&work) {
            Ok((store, loaded)) => {
                if !loaded.notes.is_empty() {
                    eprintln!("axio-shell-ui: settings.json: {:?}", loaded.notes);
                }
                Some(store)
            }
            Err(e) => {
                eprintln!("axio-shell-ui: settings.json not read ({e}); changes will not be saved");
                None
            }
        };
        let mut settings = store.as_ref().map(|s| s.get().clone()).unwrap_or_default();
        // A missing choice follows the first host, including files written
        // when "gecko" was the legacy sentinel for no selection.
        let saved = settings.default_engine.map(EngineChoice::name);
        let default_engine = saved.and_then(|name| engines.iter().find(|e| e.name == name))
            .map_or(engines[0].name, |e| e.name);
        let default_note = saved.filter(|name| *name != default_engine).map(|saved| {
            format!(
                "{} was chosen for new tabs, but this copy cannot run it: new tabs open in {}",
                engine_label(saved),
                engine_label(default_engine)
            )
        });
        if let Some(note) = &default_note {
            eprintln!("axio-shell-ui: {note}");
        }
        let fixture_search = !cfg.search_template.is_empty();
        if fixture_search {
            settings.search.name = "Local fixture".into();
            settings.search.template = cfg.search_template.clone();
        }
        settings.max_suggestions = crate::model::layout::MAX_SUGGESTIONS as u8;
        let histories = Histories::new(&work.join("history"));
        let browser = Browser::new(shell, settings, histories, "Personal", 1);
        let mut engine =
            Engine {
            browser,
            compositor,
            content,
            page_inputs: Vec::new(),
            events: Vec::new(),
            host_log: log,
            tree,
            engines,
            default_engine,
            default_note,
            failures: Vec::new(),
            #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
            reopen: None,
            app_active: true,
            #[cfg(target_os = "macos")]
            pinch: Pinch::default(),
            #[cfg(target_os = "macos")]
            dragging_divider: false,
            split_width: None,
            stacked: false,
            divider_menu: None,
            menu_press: None,
            page_menu: None,
            shown: String::new(),
            scale_120: cfg.scale_120,
            size: (w, h),
            work: work.clone(),
            store,
            fixture_search,
        };
        for (i, url) in cfg.pages.iter().enumerate() {
            engine.open(url, i == 0)?;
        }
        Ok(engine)
    }

    #[cfg(target_os = "macos")]
    fn backend(geometry: &native_compositor::Geometry, soft: bool) -> (Box<dyn Backend>, Content) {
        if soft {
            let (b, shared) = content::Soft::new(geometry);
            return (Box::new(b), Content::Image(shared));
        }
        let view = content::MacView::new(geometry);
        let handle = view.handle();
        (Box::new(view), Content::View(handle))
    }

    #[cfg(not(target_os = "macos"))]
    fn backend(geometry: &native_compositor::Geometry, _soft: bool) -> (Box<dyn Backend>, Content) {
        let (b, shared) = content::Soft::new(geometry);
        (Box::new(b), Content::Image(shared))
    }

    pub fn content(&self) -> &Content {
        &self.content
    }

    pub fn host_log(&self) -> &Path {
        &self.host_log
    }

    /// What bounds the engine host's process tree (`Supervisor::tree_boundary` at the start).
    pub fn tree_boundary(&self) -> &str {
        &self.tree
    }

    pub fn browser(&self) -> &Browser {
        &self.browser
    }

    /// For tests and tools (test commands to a test host, slots).
    pub fn browser_mut(&mut self) -> &mut Browser {
        &mut self.browser
    }

    pub fn compositor(&self) -> &Compositor {
        &self.compositor
    }

    /// The engine new tabs open in.
    pub fn engine_name(&self) -> &'static str {
        self.default_engine
    }

    /// The engines this window runs, `host` first.
    pub fn engines(&self) -> Vec<&'static str> {
        self.engines.iter().map(|e| e.name).collect()
    }

    pub fn open(&mut self, url: &str, select: bool) -> Result<TabId, String> {
        let engine = self.default_engine;
        self.open_in(engine, url, select)
    }

    /// Opens `url` in a new tab of `engine` (one of [`Engine::engines`]).
    pub fn open_in(&mut self, engine: &str, url: &str, select: bool) -> Result<TabId, String> {
        let Some(slot) = self.engines.iter().find(|e| e.name == engine).map(|e| e.name) else {
            return Err(format!("open {url}: {} is not an engine of this window", engine_label(engine)));
        };
        let before = self.browser.visible();
        let opened = if url == NEW_TAB_URL {
            self.browser.open_start_tab(slot, select)
        } else {
            self.browser.open_tab(None, slot, url, select)
        };
        // Even when it failed part way, the compositor shows what the strip now shows.
        self.follow_visible(before);
        match opened {
            Ok(tab) => {
                self.failures.retain(|(e, _)| *e != slot);
                Ok(tab)
            }
            Err(e) => {
                let why = format!("{e:?}");
                self.failures.retain(|(e, _)| *e != slot);
                self.failures.push((slot, why.clone()));
                Err(format!("open {url} in {}: {why}", engine_label(slot)))
            }
        }
    }

    /// The tab on screen again, in `engine`: a new tab there loads the same address (only
    /// the address: each engine has its own profile, so its cookies, sign-ins and storage
    /// stay where they were), takes the old tab's place and goes on screen; the old tab
    /// closes. Nothing changes when the new one cannot be opened.
    pub fn reopen_in(&mut self, engine: &str) -> Result<TabId, String> {
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        if self.reopen_pending() {
            return Err("An engine switch is already in progress".into());
        }
        let old = self.browser.visible().ok_or("reopen: no tab on screen")?;
        let pair = self.compositor.split();
        let t = self.browser.shell().tab(old).ok_or("reopen: no tab on screen")?;
        if t.slot.engine == engine {
            return Err(format!("the tab already runs in {}", engine_label(engine)));
        }
        let url = if t.nav.generation() > 0 && !t.nav.url().is_empty() { t.nav.url().to_owned() } else { NEW_TAB_URL.to_owned() };
        #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
        if url == NEW_TAB_URL && (engine == "gecko" || t.slot.engine == "gecko")
            && (t.nav.pending().is_some() || t.nav.page_pending().is_some()) {
            return Err("Wait for the current page to finish opening".into());
        }
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        if url != NEW_TAB_URL {
            match (t.slot.engine.as_str(), engine) {
                ("webkit" | "chromium", "gecko") => return self.prepare_reopen(old, url, "gecko"),
                ("gecko", "webkit") => return self.prepare_reopen(old, url, "webkit"),
                ("gecko", "chromium") => return self.prepare_reopen(old, url, "chromium"),
                _ => {}
            }
        }
        let index = self.browser.strip().active_space().tabs.iter().position(|id| *id == old).unwrap_or(0);
        let new = self.open_in(engine, &url, true)?;
        let _ = self.move_tab(new, index);
        if let Err(e) = self.close(old) {
            self.events.push(format!("reopen: old tab not closed: {e}"));
        } else if let Some((tabs, percent)) = pair {
            // The replacement is still loading. Its own cover stays in place.
            let replaced = tabs.map(|id| if id == old { new } else { id });
            let result = self.browser.split(replaced[0], replaced[1]);
            self.split_width = Some((replaced, percent));
            self.sync_view();
            if let Err(e) = result { self.events.push(format!("restore split: {e:?}")); }
        }
        Ok(new)
    }

    /// The engine of `tab`.
    pub fn tab_engine(&self, tab: TabId) -> Option<&'static str> {
        let t = self.browser.shell().tab(tab)?;
        self.engines.iter().find(|e| e.name == t.slot.engine).map(|e| e.name)
    }

    /// New tabs open in `engine` from now on, saved in `settings.json` (kept across
    /// restarts). Refused for an engine this copy cannot run.
    pub fn set_default_engine(&mut self, engine: &str) -> Result<(), String> {
        let slot = self.engines.iter().find(|e| e.name == engine).map(|e| e.name).ok_or_else(|| {
            format!("{} is not available in this copy", engine_label(engine))
        })?;
        let choice = EngineChoice::from_name(slot);
        if let (Some(choice), Some(store)) = (choice, self.store.as_mut()) {
            let mut saved = store.get().clone();
            saved.default_engine = Some(choice);
            store.commit(saved).map_err(|e| format!("settings.json: {e}"))?;
        } else if choice.is_some() {
            return Err("settings.json could not be read; nothing is saved".into());
        }
        self.default_engine = slot;
        self.default_note = None;
        Ok(())
    }

    /// Why the saved engine for new tabs is not the one in use, if it is not.
    pub fn default_note(&self) -> Option<&str> {
        self.default_note.as_deref()
    }

    /// The last failure to open a tab in `engine` (cleared by the next tab that opens).
    pub fn failure(&self, engine: &str) -> Option<&str> {
        self.failures.iter().find(|(e, _)| *e == engine).map(|(_, w)| w.as_str())
    }

    /// The compositor and the content view follow the strip after a change that may have
    /// put another tab on screen, also one that then failed to load (review, 12 Dec): the
    /// strip's change is made before the load, so the window must show it either way.
    fn follow_visible(&mut self, before: Option<TabId>) {
        let now = self.browser.visible();
        if now != before || self.compositor.split().is_some() {
            self.sync_view();
        }
    }

    fn sync_view(&mut self) {
        let Some(now) = self.browser.visible() else { return };
        self.switched();
        let space = self.browser.strip().active_space();
        if let Some(pair) = space.split.filter(|p| p.contains(now)) {
            let percent = self.split_width.filter(|(tabs, _)| *tabs == pair.tabs()).map_or(50, |(_, pct)| pct);
            self.compositor.show_pair(pair.tabs(), now, percent, self.stacked);
        } else {
            self.compositor.select(self.browser.shell_mut(), now);
        }
    }

    /// Bind the menu action to two actual documents, never to a row index. When
    /// invoked on a background row, prefer the page the user was looking at.
    pub(crate) fn split_candidate(&self, preferred: Option<TabId>) -> Option<[TabId; 2]> {
        if !self.compositor.supports_split() || self.compositor.split().is_some() { return None; }
        let space = self.browser.strip().active_space();
        let focus = space.selected?;
        choose_pair(&space.tabs, focus, preferred, |id| {
            self.browser.tab(id).is_some_and(|t| t.binding.is_some() && t.panel.is_none()
                && t.nav.generation() > 0 && t.nav.error().is_none() && !t.cover.covered()
                && (t.nav.url().starts_with("https://") || t.nav.url().starts_with("http://")))
        })
    }

    pub(crate) fn split_pages(&mut self, tabs: [TabId; 2], percent: u32) -> Result<(), String> {
        self.split_pages_with_left(tabs, tabs[0], percent)
    }

    /// As [`Self::split_pages`], with `left` in the left pane whatever the order of the two
    /// rows is (a tab dropped on a side of the page goes to that side). The same checks: the
    /// pair is the one the selected page can make now, both with a loaded page.
    pub(crate) fn split_pages_with_left(&mut self, mut tabs: [TabId; 2], left: TabId, percent: u32) -> Result<(), String> {
        let focus = self.browser.visible().ok_or("no selected page")?;
        let partner = tabs.iter().copied().find(|t| *t != focus).ok_or("no second tab")?;
        if self.split_candidate(Some(partner)) != Some(tabs) {
            return Err("Both tabs must still have a loaded page".into());
        }
        if tabs[1] == left { tabs.swap(0, 1); }
        self.stacked = false;
        let result = self.browser.split(tabs[0], tabs[1]);
        self.split_width = Some((tabs, percent.clamp(25, 75)));
        self.sync_view();
        result.map_err(|e| format!("{e:?}"))
    }

    pub(crate) fn join_pages(&mut self) -> Result<(), String> {
        let result = self.browser.join(self.browser.strip().active());
        self.split_width = None;
        self.sync_view();
        result.map(|_| ()).map_err(|e| format!("{e:?}"))
    }

    /// Move the focused document to the requested side, retaining both targets.
    pub(crate) fn arrange_pair(&mut self, stacked: bool, side: usize) -> Result<(), String> {
        let (mut tabs, pct) = self.compositor.split().ok_or("no visible pair")?;
        let focus = self.browser.visible().ok_or("missing focus")?;
        if tabs[side] != focus {
            tabs.swap(0, 1);
            self.browser.split(tabs[0], tabs[1]).map_err(|e| format!("{e:?}"))?;
        }
        self.stacked = stacked;
        self.split_width = Some((tabs, pct));
        self.sync_view();
        Ok(())
    }

    pub(crate) fn resize_pair(&mut self, percent: u32) {
        if let Some((tabs, _)) = self.compositor.split() && let Some(focus) = self.browser.visible() {
            self.compositor.show_pair(tabs, focus, percent, self.stacked);
            self.split_width = self.compositor.split();
        }
    }

    /// The visible tab changes: nothing that arrives from now until the next refresh is
    /// aimed at the new one (the window has not shown it yet).
    fn switched(&mut self) {
        self.divider_menu = None;
        self.menu_press = None;
        self.page_menu = None;
        #[cfg(target_os = "macos")]
        { self.pinch.active = None; self.dragging_divider = false; }
        #[cfg(target_os = "macos")]
        if let Content::View(view) = &self.content {
            if content::shown_route().is_some() {
                content::forget_presses(view);
            }
            if content::set_route(None) {
                content::end_composition(view);
            }
        }
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        self.resize_for_display(w, h, self.scale_120);
    }

    /// The content area changed size (the sidebar collapsed or expanded, the window was
    /// resized) or the window moved to a display of another backing scale. Every target
    /// gets the new size and scale (TARGET_CONFIG); a remote-layer page shows only what its
    /// host confirmed it drew at that size (contract §17a.1). `true`: something changed.
    pub fn resize_for_display(&mut self, w: u32, h: u32, scale_120: u32) -> bool {
        let (w, h) = (w.clamp(1, 8192), h.clamp(1, 8192));
        let scale_120 = scale_120.clamp(native_surface::wire::MIN_SCALE_120, native_surface::wire::MAX_SCALE_120);
        if (w, h) == self.size && scale_120 == self.scale_120 {
            return false;
        }
        self.size = (w, h);
        self.scale_120 = scale_120;
        self.compositor.resize(content::geometry(w, h, scale_120));
        true
    }

    pub fn content_size(&self) -> (u32, u32) {
        self.size
    }

    /// Whether the page has keyboard focus in the window (the UI decides: the address bar,
    /// the sidebar and every other control take keys away from the page, I5). On macOS the
    /// content view's own first-responder state is used instead (see `tick`).
    pub fn set_page_focus(&mut self, focused: bool) {
        if self.compositor.page_focused() != focused {
            self.compositor.set_page_focus(focused);
            // The compositor ended a composition on the page (IME_FINISH): the view drops its
            // marked text too, so nothing of it continues when the page has the keyboard again
            // (the view also does this itself when it resigns first responder).
            #[cfg(target_os = "macos")]
            if !focused && let Content::View(view) = &self.content {
                content::end_composition(view);
            }
        }
    }

    /// One refresh. Returns whether anything the window draws may have changed.
    pub fn tick(&mut self) -> bool {
        // Input first: each event goes to the tab and document it was aimed at, or nowhere.
        #[cfg(target_os = "macos")]
        if let Content::View(view) = &self.content {
            let view = view.clone();
            let (focused, active) = content::view_state(&view);
            self.set_page_focus(focused);
            if active != self.app_active {
                self.app_active = active;
                self.dragging_divider = false;
                self.pinch.active = None;
                self.compositor.set_app_active(active);
            }
            for e in content::take_view_events() {
                self.view_event(e);
            }
            if let Some((x, y, display)) = content::screen_origin(&view) {
                self.compositor.place(x, y, display);
            }
        }
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        let withdrew_reopen = self.before_reopen_frame();
        let shell_events: Vec<ShellEvent> = self.compositor.frame(self.browser.shell_mut());
        let events = self.browser.absorb(shell_events);
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        let reopen_changed = self.poll_reopen() || withdrew_reopen;
        #[cfg(target_os = "macos")]
        if let Content::View(view) = &self.content {
            let route = self.compositor.route(self.browser.shell());
            view.focus_pane(self.compositor.split().map_or(0, |(tabs, _)| {
                if Some(tabs[0]) == self.browser.visible() { 1 } else { 2 }
            }));
            if content::shown_route() != route {
                self.pinch.active = None;
                content::forget_presses(view);
            }
            if content::set_route(route) {
                content::end_composition(view);
            }
            // Secure keyboard entry and the input method follow the shown page's field.
            content::set_secure(view, self.compositor.secure_input_shown());
            match self.compositor.text_input_shown() {
                Some((mode, caret, composing)) => content::set_text_input(
                    view,
                    mode as u8,
                    (caret.x as f64 + f64::from(self.compositor.focused_pane().0.0), caret.y as f64 + f64::from(self.compositor.focused_pane().0.1), caret.width as f64, caret.height as f64),
                    composing,
                ),
                None => content::set_text_input(view, TextMode::None as u8, (0.0, 0.0, 0.0, 0.0), false),
            }
        }
        let shown = self.shown_fingerprint();
        let changed = !events.is_empty() || shown != self.shown;
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        let changed = changed || reopen_changed;
        self.shown = shown;
        for event in events {
            if let BrowserEvent::Shell(ShellEvent::PageMenu { tab, target, generation, link, selection, editable }) = event {
                // Never log link addresses. A host supplies context, never a popup position
                // or an action. Only a recent secondary press in the shown document counts.
                if let Some((route, point, at)) = self.menu_press.take()
                    && (route.tab, route.target, route.generation) == (tab, target, generation)
                    && at.elapsed() < std::time::Duration::from_secs(2)
                    && self.compositor.route(self.browser.shell()) == Some(route)
                {
                    let link = url::Url::parse(&link).ok().filter(|u| matches!(u.scheme(), "http" | "https")
                        && u.has_host() && u.username().is_empty() && u.password().is_none()).map(String::from);
                    self.page_menu = Some(PageMenu { route, point, link, selection, editable });
                }
            } else {
                self.events.push(format!("{event:?}"));
            }
        }
        if self.events.len() > 512 {
            self.events.drain(..256);
        }
        changed
    }

    /// Everything of the record the window shows, as one comparable string.
    fn shown_fingerprint(&self) -> String {
        format!("{:?}|{:?}|{:?}|{:?}|{:?}", (self.compositor.split(), self.stacked), self.browser.address(), self.tabs(), self.zoom_percent(),
            self.compositor.text_input_shown().map(|(mode, _, composing)| (mode, composing)))
    }

    /// Wakes when a host sends anything: its control channel (the supervisor's) and its
    /// surface channel (the compositor's). The window sleeps on these instead of polling.
    /// On macOS also the content view's: it rings when AppKit hands it a page-bound event
    /// or focus or the app's activation changes, so input is routed at once, not at the
    /// next host message or the idle fallback.
    pub fn wakers(&self) -> Vec<std::sync::Arc<native_engine::channel::Wake>> {
        #[allow(unused_mut)]
        let mut wakers = vec![self.browser.shell().host_waker(), self.compositor.waker()];
        #[cfg(target_os = "macos")]
        if matches!(self.content, Content::View(_)) {
            wakers.push(content::view_waker());
        }
        wakers
    }

    /// When the window must refresh even if nothing wakes it (a remote-layer size answer is
    /// due, §17a.1 item 1).
    pub fn deadline(&self) -> Option<std::time::Instant> {
        self.compositor.deadline()
    }

    /// Something is in flight (a navigation, a cover waiting for its first frame, a frame
    /// waiting for its fence): refresh at the display rate. Otherwise the window sleeps
    /// until a host writes (idle CPU, T5). A cover held by a panel (a crash, a host that
    /// failed, an unloaded tab) waits for the user, not for a frame: it is not busy.
    pub fn busy(&self) -> bool {
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
        if self.reopen_pending() { return true; }
        let shell = self.browser.shell();
        let visible = self.browser.visible();
        if visible.is_some_and(|id| shell.waiting_for_host(id).is_some()) {
            return true;
        }
        if let Some(other) = self.compositor.other_report()
            && let Some(tab) = other.selected.and_then(|id| shell.tab(id))
            && tab.panel.is_none() && tab.nav.error().is_none()
            && (tab.loading || tab.nav.pending().is_some() || other.covered) {
            return true;
        }
        let current = visible.and_then(|t| shell.tab(t));
        if current.is_some_and(|t| !t.loading && t.binding.is_none() && t.nav.generation() == 0 && t.nav.pending().is_none() && t.panel.is_none()) {
            return self.compositor.pending_fences() > 0;
        }
        let tab = current.map(|t| TabState {
            navigating: t.nav.pending().is_some() || t.nav.page_pending().is_some() || t.loading,
            covered: t.cover.covered(),
            panel: t.panel.is_some(),
        });
        let shown = self.compositor.last_report().map(|r| (r.selected == visible, r.covered));
        // A resize in flight: refresh until the host's size answer is shown (§17a.1).
        busy(tab, shown, self.compositor.pending_fences()) || self.compositor.resizing(shell)
    }

    /// Secure keyboard entry is on (macOS: the content view holds it).
    pub fn secure_entry(&self) -> bool {
        #[cfg(target_os = "macos")]
        if let Content::View(view) = &self.content {
            return content::secure(view);
        }
        self.compositor.secure_input_shown()
    }

    pub fn tabs(&self) -> Vec<TabRow> {
        let visible = self.browser.visible();
        let strip = self.browser.strip();
        strip
            .active_space()
            .tabs
            .iter()
            .filter_map(|id| self.browser.tab(*id))
            .map(|t| {
                let host = if t.nav.generation() > 0 { origin_host(t.nav.origin()) } else { String::new() };
                // The page chose its title: cleaned, and never one that reads as an address.
                let name = crate::model::page_name(&t.title, if host.is_empty() { "New tab" } else { &host });
                TabRow {
                    id: t.id,
                    title: t.title.clone(),
                    has_icon: t.favicon.is_some(),
                    favicon_revision: t.favicon_revision,
                    history_bounds: t.history_bounds,
                    name,
                    host,
                    selected: Some(t.id) == visible,
                    loading: t.nav.pending().is_some() || t.loading,
                    covered: t.cover.covered() || t.panel.is_some(),
                    engine: self.browser.shell().tab(t.id).map(|s| s.slot.engine.clone()).unwrap_or_default(),
                }
            })
            .collect()
    }

    pub fn select(&mut self, tab: TabId) -> Result<(), String> {
        let before = self.browser.visible();
        let selected = self.browser.select(tab);
        if selected.is_ok() && before == Some(tab) {
            // Selecting the tab on screen again: the compositor shows it (as before).
            self.sync_view();
            return Ok(());
        }
        self.follow_visible(before);
        selected.map_err(|e| format!("{e:?}"))
    }

    /// A native start tab without a host, on screen when `select`.
    pub fn new_tab(&mut self, select: bool) -> Result<TabId, String> {
        self.open(NEW_TAB_URL, select)
    }

    /// Closes `tab`. The window always keeps a tab: closing the last one opens a new, empty
    /// tab first (and that is the answer's `opened`). When the tab on screen closes, the strip
    /// picks the next one (the one used before it) and the compositor shows that.
    pub fn close(&mut self, tab: TabId) -> Result<Closed, String> {
        let tabs = self.browser.strip().active_space().tabs.clone();
        if !tabs.contains(&tab) {
            return Err(format!("close: no tab {}", tab.0));
        }
        let opened = if tabs.len() == 1 { Some(self.new_tab(true)?) } else { None };
        let before = self.browser.visible();
        let result = self.browser.close_tab(tab);
        if self.browser.tab(tab).is_some() {
            // Refused before anything changed.
            return Err(match result {
                Err(e) => format!("close {}: {e:?}", tab.0),
                Ok(()) => format!("close {}: still open", tab.0),
            });
        }
        // Closed. The tab now on screen may have failed to load (a discarded tab whose host
        // cannot start): it is on screen all the same, covered, and the failure is reported.
        self.follow_visible(before);
        let failed = result.err().map(|e| format!("{e:?}"));
        Ok(Closed { selected: self.browser.visible(), opened, failed })
    }

    /// Moves `tab` to `index` in the tab list (clamped; pinned tabs stay first). Returns where
    /// it went.
    pub fn move_tab(&mut self, tab: TabId, index: usize) -> Result<usize, String> {
        let space = self.browser.strip().active();
        self.browser.move_tab(tab, space, index).map_err(|e| format!("move {}: {e:?}", tab.0))
    }

    /// Reloads the tab on screen, for the user.
    pub fn reload(&mut self) -> Result<(), String> {
        let tab = self.browser.visible().ok_or("reload: no tab on screen")?;
        self.browser.shell_mut().reload(tab, NavCause::User).map_err(|e| format!("reload {}: {e:?}", tab.0))
    }

    pub fn zoom_percent(&self) -> Option<u16> {
        let t = self.browser.tab(self.browser.visible()?)?;
        if t.panel.is_some() || t.binding.is_none() { return None; }
        t.zoom_percent
    }

    pub fn zoom(&mut self, op: native_engine::supervisor::PageZoom) {
        let Some(tab) = self.browser.visible() else { return };
        let Some(name) = self.tab_engine(tab) else { return };
        if self.engines.iter().any(|e| e.name == name && e.page_zoom) {
            self.browser.shell_mut().page_zoom(tab, op);
        }
    }

    /// Back (Cmd-[) or Forward (Cmd-]): one step in the engine's own history of the tab on
    /// screen. Its load is the page's, as a click on a link would be.
    pub fn history(&mut self, back: bool) -> Result<(), String> {
        let what = if back { "back" } else { "forward" };
        let tab = self.browser.visible().ok_or_else(|| format!("{what}: no tab on screen"))?;
        let history = self.tab_engine(tab).and_then(|n| self.engines.iter().find(|e| e.name == n)).is_some_and(|e| e.history);
        if !history {
            return Err(format!("{what}: not supported by this engine host"));
        }
        if self.browser.shell_mut().history(tab, back) { Ok(()) } else { Err(format!("{what} {}: no live document", tab.0)) }
    }

    /// The work folder (profile, history, settings files).
    pub fn work(&self) -> &Path {
        &self.work
    }

    /// Settings lists the engines this copy can run and explains any unavailable ones.
    /// Only engines with a slot can be chosen.
    pub fn engine_choices(&self) -> Vec<EngineInfo> {
        let visible = self.browser.visible().and_then(|t| self.tab_engine(t));
        let mut names: Vec<&'static str> = vec!["webkit", "chromium", "gecko"];
        for e in &self.engines {
            if !names.contains(&e.name) {
                names.push(e.name);
            }
        }
        names
            .into_iter()
            .map(|name| {
                let runs = self.engines.iter().any(|e| e.name == name);
                let unavailable = match name {
                    _ if runs => None,
                    "gecko" => Some("not available in AxioSozo Native"),
                    "chromium" => Some("its host is not part of this copy"),
                    _ => Some("its host is not part of this run"),
                };
                EngineInfo {
                    option: engine_option(name, "engine"),
                    label: engine_label(name),
                    default: self.default_engine == name,
                    unavailable,
                    reopen: (runs && visible.is_some() && visible != Some(name)).then(|| engine_option(name, "reopen")),
                }
            })
            .collect()
    }

    /// The engine of the tab on screen, by its display name.
    pub fn visible_engine(&self) -> Option<&'static str> {
        let tab = self.browser.visible()?;
        let t = self.browser.shell().tab(tab)?;
        Some(engine_label(&t.slot.engine))
    }

    /// The search the address bar uses, by name.
    pub fn search_name(&self) -> String {
        self.browser.settings().search.name.clone()
    }

    /// A development run searches the local fixture and cannot change it.
    pub fn fixture_search(&self) -> bool {
        self.fixture_search
    }

    /// Changes the address bar's search and saves it in `settings.json`. Refused for a bad
    /// template (native-shell's rules) and in development runs.
    pub fn set_search(&mut self, name: &str, template: &str) -> Result<(), String> {
        if self.fixture_search {
            return Err("development runs use the local fixture search".into());
        }
        let store = self.store.as_mut().ok_or("settings.json could not be read; nothing is saved")?;
        let mut saved = store.get().clone();
        saved.search.name = name.into();
        saved.search.template = template.into();
        store.commit(saved.clone()).map_err(|e| format!("settings.json: {e}"))?;
        let mut live = self.browser.settings().clone();
        live.search = saved.search;
        self.browser.set_settings(live);
        Ok(())
    }

    /// Clears the browsing history of the profile (what the address bar suggests).
    pub fn clear_history(&mut self) -> Result<(), String> {
        self.browser.clear_history(1, None)
    }

    pub fn address(&self) -> Option<AddressView> {
        self.browser.address()
    }
    pub fn edit_address(&mut self, text: &str) {
        self.browser.edit_address(text);
    }
    pub fn revert_address(&mut self) {
        self.browser.revert_address();
    }
    /// The omnibox's rows, with their titles made safe to show: cleaned, and dropped when
    /// they read as an address (the row's own address is its identity; a title is a page's
    /// claim).
    pub fn suggestions(&mut self, text: &str) -> Vec<Suggestion> {
        let mut rows = self.browser.suggestions(text);
        for s in &mut rows {
            if !matches!(s.kind, SuggestionKind::OpenTab(_) | SuggestionKind::History) {
                continue;
            }
            let t = crate::model::clean_title(&s.title);
            s.title = if crate::model::looks_like_address(&t) { String::new() } else { t };
        }
        rows
    }
    pub fn open_from_bar(&mut self, text: &str, chosen: Option<&Suggestion>) -> Result<(TabId, Interpretation), BrowserError> {
        let before = self.browser.visible();
        let result = self.browser.open_from_bar(self.default_engine, text, chosen);
        self.follow_visible(before);
        result
    }

    pub fn submit_address(&mut self) -> Result<Interpretation, BrowserError> {
        self.browser.submit_address()
    }
    pub fn accept_suggestion(&mut self, s: &Suggestion) -> Result<Interpretation, BrowserError> {
        let before = self.browser.visible();
        let r = self.browser.accept_suggestion(s);
        self.follow_visible(before);
        r
    }

    /// A key meant for the page (the UI's page element: headless tests and Linux), through the
    /// compositor's input routing: reserved shortcuts never reach a page, nothing reaches a
    /// page that does not show its committed document or does not have focus.
    pub fn page_key(&mut self, key: PageKey) -> Routed {
        let routed = self.compositor.key(
            self.browser.shell(),
            Key {
                target: 0,
                input_seq: 0,
                document_generation: 0,
                timestamp_ns: 0,
                modifiers: key.modifiers,
                code: key.code,
                native_code: 0,
                kind: if key.up {
                    KeyKind::Up
                } else if key.repeat {
                    KeyKind::Repeat
                } else {
                    KeyKind::Down
                },
                text: if key.up { Vec::new() } else { key.text.encode_utf16().collect() },
            },
        );
        let label = if key.up {
            " up"
        } else if key.repeat {
            " repeat"
        } else {
            ""
        };
        let what = format!("key{label} {:?}", if key.up { "" } else { key.text.as_str() });
        self.page_inputs.push(PageInput { what, routed: format!("{routed:?}"), code: key.code });
        routed
    }

    /// One event of the content view, routed against what the window showed when it arrived.
    #[cfg(target_os = "macos")]
    fn view_event(&mut self, mut e: content::ViewEvent) {
        let (window_x, window_y) = (e.x, e.y);
        if let Some((tabs, _)) = self.compositor.split() {
            if e.kind == 15 {
                // AppKit sends only a click on the native grip or a drop onto
                // one of the four edges. Nothing here is an input to a page.
                if e.route != self.compositor.route(self.browser.shell()) { return; }
                if e.mac_code == 0 {
                    self.divider_menu = Some((e.x as f32, e.y as f32));
                } else if (1..=4).contains(&e.mac_code) {
                    if let Err(err) = self.arrange_pair(e.mac_code > 2, ((e.mac_code - 1) % 2) as usize) {
                        self.events.push(format!("move pane: {err}"));
                    }
                }
                return;
            }
            let ((x, y), g) = self.compositor.focused_pane();
            let c = g.content();
            let inside = (x as f64..(x + c.width) as f64).contains(&e.x)
                && (y as f64..(y + c.height) as f64).contains(&e.y);
            if e.kind == 14 && !inside {
                self.pinch.active = None;
                return;
            }
            if matches!(e.kind, 3..=6) {
                let (gap, usable) = self.compositor.divider();
                let first = self.compositor.pane_geometry(0).content();
                let (pos, edge) = if self.stacked { (e.y, first.height) } else { (e.x, first.width) };
                let edge = edge as f64;
                let next = edge + gap as f64;
                if e.kind == 3 && e.button == 1 && (edge - 2.0..next + 2.0).contains(&pos) {
                    self.dragging_divider = e.clicks != 2;
                    if e.clicks == 2 { self.resize_pair(50); }
                    return;
                }
                if self.dragging_divider {
                    if e.kind == 4 { self.dragging_divider = false; }
                    if matches!(e.kind, 4 | 5) && e.button == 1 {
                        let percent = ((pos - gap as f64 * 0.5) * 100. / usable as f64).round() as u32;
                        self.resize_pair(percent);
                    }
                    return;
                }
                if e.kind == 3 && !inside {
                    let bounds = self.compositor.geometry().content();
                    if !(0.0..bounds.width as f64).contains(&e.x) || !(0.0..bounds.height as f64).contains(&e.y)
                        || (edge..next).contains(&pos) { return; }
                    // Focus only. Never replay a press on a different document.
                    if e.route == self.compositor.route(self.browser.shell()) {
                        let _ = self.select(tabs[usize::from(pos >= next)]);
                    }
                    return;
                }
                if e.kind == 6 && !inside { return; }
                e.x -= x as f64;
                e.y -= y as f64;
            }
        }
        // A press the input method took: new input, the compositor's word of it (a
        // composition the shell ended is behind us).
        if e.kind == 14 {
            let route = e.route.filter(|r| Some(*r) == self.compositor.route(self.browser.shell()));
            if let Some(op) = self.pinch.step(route, e.phase, e.dx) { self.zoom(op); }
            return;
        }
        if e.kind == 12 {
            self.compositor.note_new_input();
            return;
        }
        let route = e.route;
        let what;
        let input = match e.kind {
            1 | 2 => {
                let kind = if e.kind == 2 {
                    KeyKind::Up
                } else if e.repeat {
                    KeyKind::Repeat
                } else {
                    KeyKind::Down
                };
                let text: Vec<u16> = if kind == KeyKind::Up { Vec::new() } else { e.text.encode_utf16().collect() };
                let label = match kind {
                    KeyKind::Up => " up",
                    KeyKind::Repeat => " repeat",
                    _ => "",
                };
                what = format!("key{label} {:?}", e.text);
                Input::Key(Key {
                    target: 0,
                    input_seq: 0,
                    document_generation: 0,
                    timestamp_ns: 0,
                    modifiers: e.modifiers,
                    code: hid_from_mac(e.mac_code),
                    native_code: e.mac_code,
                    kind,
                    // A key that types more than the wire carries types nothing (its key events still go).
                    text: if text.len() <= native_surface::wire::MAX_KEY_TEXT { text } else { Vec::new() },
                })
            }
            3..=5 => {
                let kind = match e.kind {
                    3 => PointerKind::Down,
                    4 => PointerKind::Up,
                    _ => PointerKind::Move,
                };
                let button = match (e.kind, e.button) {
                    (5, _) => Button::None,
                    (_, 3) => Button::Right,
                    (_, 2) => Button::Middle,
                    _ => Button::Left,
                };
                what = format!("pointer {kind:?} {:.0},{:.0}", e.x, e.y);
                Input::Pointer(Pointer {
                    target: 0,
                    input_seq: 0,
                    document_generation: 0,
                    timestamp_ns: 0,
                    x_256: (e.x * 256.0) as i32,
                    y_256: (e.y * 256.0) as i32,
                    modifiers: e.modifiers,
                    buttons: view_buttons(kind, e.button),
                    pointer_id: 0,
                    // W3C: 0.5 while a button is pressed, 0 otherwise.
                    pressure: if view_buttons(kind, e.button) != 0 { 0x8000 } else { 0 },
                    kind,
                    button,
                    pointer_type: PointerType::Mouse,
                    click_count: view_click_count(kind, e.clicks),
                })
            }
            6 => {
                let clamp = |v: f64| (v * 256.0).clamp(-(native_surface::wire::MAX_WHEEL_256 as f64), native_surface::wire::MAX_WHEEL_256 as f64) as i32;
                what = format!("wheel {:.0},{:.0}", e.dx, e.dy);
                Input::Wheel(Wheel {
                    target: 0,
                    input_seq: 0,
                    document_generation: 0,
                    timestamp_ns: 0,
                    x_256: (e.x * 256.0) as i32,
                    y_256: (e.y * 256.0) as i32,
                    dx_256: clamp(e.dx),
                    dy_256: clamp(e.dy),
                    modifiers: e.modifiers,
                    delta_mode: DeltaMode::Pixel,
                    phase: wire_phase(e.phase),
                    momentum_phase: wire_phase(e.momentum),
                    precise: e.precise,
                })
            }
            7 => {
                let (text, selection_start, selection_end) = ime_text(&e.text, e.selection);
                what = "composition".into();
                Input::ImeSetComposition(ImeSetComposition {
                    target: 0,
                    input_seq: 0,
                    document_generation: 0,
                    replacement: None,
                    selection_start,
                    selection_end,
                    text,
                    underlines: Vec::new(),
                })
            }
            8 => {
                let (text, _, _) = ime_text(&e.text, (0, 0));
                what = "commit".into();
                if text.is_empty() {
                    return;
                }
                Input::ImeCommit(ImeCommit { target: 0, input_seq: 0, document_generation: 0, replacement: None, relative_cursor: 0, text })
            }
            9 => {
                what = "composition finished".into();
                Input::ImeFinish(ImeFinish { target: 0, input_seq: 0, document_generation: 0, keep_selection: true })
            }
            10 => {
                what = "composition cancelled".into();
                Input::ImeCancel(ImeCancel { target: 0, input_seq: 0, document_generation: 0 })
            }
            _ => return,
        };
        // An event that arrived while nothing could take input is aimed at nothing.
        let routed = match route {
            Some(route) => self.compositor.send_input(self.browser.shell(), Some(route), input),
            None => Routed::Dropped("no_route"),
        };
        if e.kind == 3 || e.kind == 1 {
            self.menu_press = match (e.kind, e.button, route, &routed) {
                (3, 3, Some(route), Routed::Page { .. }) => Some((route, (window_x as f32, window_y as f32), std::time::Instant::now())),
                _ => None,
            };
        }
        // Pointer moves are many: only those that did not reach the page are recorded.
        if e.kind != 5 || !matches!(routed, Routed::Page { .. }) {
            self.page_inputs.push(PageInput { what, routed: format!("{routed:?}"), code: 0 });
            if self.page_inputs.len() > 256 {
                self.page_inputs.drain(..128);
            }
        }
    }

    pub fn errors(&self) -> Vec<String> {
        self.compositor.errors()
    }
}

/// `scheme://host[:port]` to `host` (an opaque origin, `null`, gives "").
pub fn origin_host(origin: &str) -> String {
    let Some((_, rest)) = origin.split_once("://") else { return String::new() };
    let host = if rest.starts_with('[') { rest.split_inclusive(']').next().unwrap_or(rest) } else { rest.split(':').next().unwrap_or(rest) };
    host.to_owned()
}

/// macOS virtual key codes to USB HID usages (page 7): the keys of `hid_from_name` (letters,
/// digits, punctuation, editing, navigation, F1-F12); others 0 (the page gets the native code).
pub fn hid_from_mac(code: u32) -> u32 {
    // kVK_ANSI_* (Carbon Events.h) in usage order: a..z, then 1..9, 0.
    const LETTERS: [u32; 26] = [
        0x00, 0x0B, 0x08, 0x02, 0x0E, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2E, 0x2D, 0x1F, 0x23, 0x0C, 0x0F, 0x01, 0x11,
        0x20, 0x09, 0x0D, 0x07, 0x10, 0x06,
    ];
    const DIGITS: [u32; 10] = [0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19, 0x1D];
    if let Some(i) = LETTERS.iter().position(|c| *c == code) {
        return 0x07_0000 | (0x04 + i as u32);
    }
    if let Some(i) = DIGITS.iter().position(|c| *c == code) {
        return 0x07_0000 | (0x1E + i as u32);
    }
    let usage = match code {
        0x24 => 0x28, // return
        0x35 => 0x29, // escape
        0x33 => 0x2A, // backspace
        0x30 => 0x2B, // tab
        0x31 => 0x2C, // space
        0x1B => 0x2D, // minus
        0x18 => 0x2E, // equal
        0x21 => 0x2F, // left bracket
        0x1E => 0x30, // right bracket
        0x2A => 0x31, // backslash
        0x29 => 0x33, // semicolon
        0x27 => 0x34, // quote
        0x32 => 0x35, // grave
        0x2B => 0x36, // comma
        0x2F => 0x37, // period
        0x2C => 0x38, // slash
        0x7A => 0x3A, // F1
        0x78 => 0x3B, // F2
        0x63 => 0x3C, // F3
        0x76 => 0x3D, // F4
        0x60 => 0x3E, // F5
        0x61 => 0x3F, // F6
        0x62 => 0x40, // F7
        0x64 => 0x41, // F8
        0x65 => 0x42, // F9
        0x6D => 0x43, // F10
        0x67 => 0x44, // F11
        0x6F => 0x45, // F12
        0x72 => 0x49, // help (Insert on PC keyboards)
        0x73 => 0x4A, // home
        0x74 => 0x4B, // page up
        0x75 => 0x4C, // forward delete
        0x77 => 0x4D, // end
        0x79 => 0x4E, // page down
        0x7C => 0x4F, // right
        0x7B => 0x50, // left
        0x7D => 0x51, // down
        0x7E => 0x52, // up
        _ => return 0,
    };
    0x07_0000 | usage
}

/// Bound the payload before narrowing selection offsets. AppKit normally
/// already did this. Never cut a Unicode scalar in half at the wire limit.
#[cfg(target_os = "macos")]
fn ime_text(text: &str, selection: (u32, u32)) -> (Vec<u16>, u16, u16) {
    const LIMIT: usize = native_surface::wire::MAX_IME_TEXT;
    const { assert!(LIMIT <= u16::MAX as usize) };
    let mut out = Vec::with_capacity(text.len().min(LIMIT));
    let mut scratch = [0u16; 2];
    for ch in text.chars() {
        let pair = ch.encode_utf16(&mut scratch);
        if out.len() + pair.len() > LIMIT {
            break;
        }
        out.extend_from_slice(pair);
    }
    let snap = |value: u32| {
        let mut n = (value as usize).min(out.len());
        if n > 0 && n < out.len() && (0xd800..0xdc00).contains(&out[n - 1]) {
            n -= 1;
        }
        n as u16
    };
    let (a, b) = (snap(selection.0), snap(selection.1));
    (out, a.min(b), a.max(b))
}

/// USB HID usage for a GPUI key name (the page element in headless tests and on Linux).
pub fn hid_from_name(key: &str) -> u32 {
    let b = key.as_bytes();
    let usage = match key {
        k if k.len() == 1 && b[0].is_ascii_lowercase() => 0x04 + (b[0] - b'a') as u32,
        k if k.len() == 1 && (b'1'..=b'9').contains(&b[0]) => 0x1E + (b[0] - b'1') as u32,
        "0" => 0x27,
        "enter" => 0x28,
        "escape" => 0x29,
        "backspace" => 0x2A,
        "tab" => 0x2B,
        "space" => 0x2C,
        "-" => 0x2D,
        "=" => 0x2E,
        "[" => 0x2F,
        "]" => 0x30,
        "\\" => 0x31,
        ";" => 0x33,
        "'" => 0x34,
        "`" => 0x35,
        "," => 0x36,
        "." => 0x37,
        "/" => 0x38,
        k if k.len() >= 2 && b[0] == b'f' && k[1..].parse::<u32>().is_ok_and(|n| (1..=12).contains(&n)) => {
            0x3A + k[1..].parse::<u32>().unwrap() - 1
        }
        "insert" => 0x49,
        "home" => 0x4A,
        "pageup" => 0x4B,
        "delete" => 0x4C,
        "end" => 0x4D,
        "pagedown" => 0x4E,
        "right" => 0x4F,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        _ => return 0,
    };
    0x07_0000 | usage
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinch_is_bound_to_one_document_and_needs_a_deliberate_motion() {
        use native_compositor::input::Route;
        use native_engine::supervisor::PageZoom;
        let mut p = Pinch::default();
        let r = Route { tab: TabId(1), target: 7, generation: 3 };
        let a = Some(r);
        assert_eq!(p.step(a, 3, 0.18), None);
        assert_eq!(p.step(a, 2, 0.05), None);
        assert_eq!(p.step(a, 3, 0.08), Some(PageZoom::In));
        assert_eq!(p.step(a, 3, -0.02), None);
        assert_eq!(p.step(a, 3, -0.12), Some(PageZoom::Out));
        for phase in [5, 6] {
            p.step(a, 2, 0.09);
            assert_eq!(p.step(a, phase, 0.2), None);
            assert_eq!(p.step(a, 3, 0.2), None);
        }
        for other in [None, Some(Route { generation: 4, ..r }), Some(Route { tab: TabId(2), ..r })] {
            p.step(a, 2, 0.08);
            assert_eq!(p.step(other, 3, 0.1), None);
            assert_eq!(p.step(a, 3, 0.1), None);
        }
    }

    #[test]
    fn origin_hosts() {
        assert_eq!(origin_host("http://bob.localhost:8080"), "bob.localhost");
        assert_eq!(origin_host("https://[::1]:443"), "[::1]");
        assert_eq!(origin_host("null"), "");
    }

    #[test]
    fn key_codes_map_to_hid_usages() {
        assert_eq!(hid_from_mac(0x25), 0x07_000F); // l
        // The real window's content view sends mac virtual key codes: every key the page
        // element (hid_from_name) knows has the same usage from macOS.
        for (mac, name) in [
            (0x1B, "-"), (0x18, "="), (0x21, "["), (0x1E, "]"), (0x2A, "\\"), (0x29, ";"), (0x27, "'"), (0x32, "`"),
            (0x2B, ","), (0x2F, "."), (0x2C, "/"), (0x7A, "f1"), (0x60, "f5"), (0x6F, "f12"), (0x72, "insert"),
            (0x73, "home"), (0x74, "pageup"), (0x75, "delete"), (0x77, "end"), (0x79, "pagedown"), (0x1D, "0"),
        ] {
            assert_eq!(hid_from_mac(mac), hid_from_name(name), "{name}");
        }
        assert_eq!(hid_from_mac(0x69), 0); // F13: not on the wire's table
        assert_eq!(hid_from_name("l"), 0x07_000F);
        assert_eq!(hid_from_name("tab"), 0x07_002B);
        assert_eq!(hid_from_name("f13"), 0);
        // Review (Astra, 12 Dec): the editing keys the GPUI page element sends (Linux).
        for (name, usage) in [
            ("left", 0x50), ("right", 0x4F), ("home", 0x4A), ("end", 0x4D), ("delete", 0x4C), ("pageup", 0x4B),
            ("pagedown", 0x4E), ("insert", 0x49), ("1", 0x1E), ("9", 0x26), ("0", 0x27), ("-", 0x2D), ("/", 0x38),
            ("f1", 0x3A), ("f12", 0x45), ("backspace", 0x2A),
        ] {
            assert_eq!(hid_from_name(name), 0x07_0000 | usage, "{name}");
        }
        assert_eq!(hid_from_name("f0"), 0);
        // The compositor's reserved shortcut table agrees: Cmd/Ctrl-L is the shell's.
        let command = if cfg!(target_os = "macos") { native_compositor::input::MOD_META } else { native_compositor::input::MOD_CONTROL };
        assert_eq!(
            native_compositor::input::shortcut(hid_from_name("l"), command),
            Some(native_compositor::input::Shortcut::FocusAddress)
        );
    }
}

/// W3C `buttons` (left 1, right 2, middle 4) of a pointer event from the content view: the
/// button held during a press and a drag (a move with a button), none on its release or a
/// plain move. The view's buttons: 1 left, 2 middle, 3 right, 0 none.
#[cfg(target_os = "macos")]
fn view_buttons(kind: PointerKind, button: u32) -> u16 {
    let mask = match button {
        1 => 1,
        3 => 2,
        2 => 4,
        _ => 0,
    };
    match kind {
        PointerKind::Up => 0,
        PointerKind::Down => if mask == 0 { 1 } else { mask },
        _ => mask,
    }
}

/// The click count a view pointer event goes out with. The wire's rule (native-surface
/// `validate`): a press or release carries 1-3, a move none. AppKit gives a release after a
/// drag, and synthesized events, a count of 0, and drags a nonzero one: sent as they came,
/// those were refused as malformed and the page never got the release (on-screen run, 12 Dec).
#[cfg(target_os = "macos")]
pub(crate) fn view_click_count(kind: PointerKind, clicks: u32) -> u8 {
    if matches!(kind, PointerKind::Down | PointerKind::Up) { clicks.clamp(1, 3) as u8 } else { 0 }
}

#[cfg(all(test, target_os = "macos"))]
mod pointer_tests {
    use super::*;

    /// Review (Astra, 12 Dec): a drag carries its pressed button to every engine. The view
    /// sends drags as moves with their button (`mouseDragged`: 1, `rightMouseDragged`: 3)
    /// and plain moves with none; the wire's `buttons` then reads down 1, drag 1, up 0.
    #[test]
    fn a_drag_keeps_its_button_pressed_in_the_buttons_mask() {
        let left: Vec<u16> =
            [(PointerKind::Down, 1), (PointerKind::Move, 1), (PointerKind::Move, 1), (PointerKind::Up, 1), (PointerKind::Move, 0)]
                .iter()
                .map(|&(k, b)| view_buttons(k, b))
                .collect();
        assert_eq!(left, vec![1, 1, 1, 0, 0]);
        let right: Vec<u16> = [(PointerKind::Down, 3), (PointerKind::Move, 3), (PointerKind::Up, 3)].iter().map(|&(k, b)| view_buttons(k, b)).collect();
        assert_eq!(right, vec![2, 2, 0]);
        assert_eq!(view_buttons(PointerKind::Down, 2), 4, "middle");
        // Every one of them is a valid wire message (a drag is a move: button None).
        for (kind, b) in [(PointerKind::Move, 1), (PointerKind::Move, 3), (PointerKind::Down, 1), (PointerKind::Up, 1)] {
            let msg = native_surface::wire::Msg::Pointer(Pointer {
                target: 1,
                input_seq: 1,
                document_generation: 1,
                timestamp_ns: 0,
                x_256: 256,
                y_256: 256,
                modifiers: 0,
                buttons: view_buttons(kind, b),
                pointer_id: 0,
                pressure: if view_buttons(kind, b) != 0 { 0x8000 } else { 0 },
                kind,
                button: if kind == PointerKind::Move { Button::None } else { Button::Left },
                pointer_type: PointerType::Mouse,
                click_count: view_click_count(kind, 1),
            });
            assert!(native_surface::wire::validate(&msg).is_ok(), "{kind:?} {b}");
        }
    }

    #[test]
    fn view_pointer_events_are_never_malformed_by_their_click_count() {
        for kind in [PointerKind::Down, PointerKind::Up, PointerKind::Move] {
            for clicks in [0, 1, 2, 3, 7] {
                let pressed = kind != PointerKind::Move;
                let msg = native_surface::wire::Msg::Pointer(Pointer {
                    target: 1,
                    input_seq: 1,
                    document_generation: 1,
                    timestamp_ns: 0,
                    x_256: 256,
                    y_256: 256,
                    modifiers: 0,
                    buttons: if kind == PointerKind::Down { 1 } else { 0 },
                    pointer_id: 0,
                    pressure: 0,
                    kind,
                    button: if pressed { Button::Left } else { Button::None },
                    pointer_type: PointerType::Mouse,
                    click_count: view_click_count(kind, clicks),
                });
                assert!(native_surface::wire::validate(&msg).is_ok(), "{kind:?} clicks {clicks}");
            }
        }
    }
}

/// What [`busy`] needs of the visible tab.
#[derive(Clone, Copy, Debug)]
pub struct TabState {
    pub navigating: bool,
    pub covered: bool,
    /// A panel (crash, host failure, unloaded) is shown in place of the page.
    pub panel: bool,
}

/// The refresh rule of [`Engine::busy`]: `shown` is the compositor's last scene (is it the
/// visible tab's, is it covered), `fences` the frames waiting for their fence.
pub fn busy(tab: Option<TabState>, shown: Option<(bool, bool)>, fences: usize) -> bool {
    let panel = tab.is_some_and(|t| t.panel);
    let tab_busy = tab.is_some_and(|t| t.navigating || (t.covered && !t.panel));
    let scene_busy = shown.is_none_or(|(visible, covered)| !visible || (covered && !panel));
    tab_busy || scene_busy || fences > 0
}

/// The wire's `Phase` from its code (the content view sends codes; unknown: none).
#[cfg(target_os = "macos")]
fn wire_phase(code: u8) -> Phase {
    Phase::ALL.iter().copied().find(|p| *p as u8 == code).unwrap_or(Phase::None)
}

#[cfg(test)]
mod busy_tests {
    use super::*;

    const IDLE: TabState = TabState { navigating: false, covered: false, panel: false };

    #[test]
    fn a_panel_waits_for_the_user_and_a_pending_fence_keeps_the_window_refreshing() {
        // A page shown, nothing in flight: idle.
        assert!(!busy(Some(IDLE), Some((true, false)), 0));
        // A crash panel: covered, but nothing will arrive without the user: idle (r8).
        let crashed = TabState { covered: true, panel: true, ..IDLE };
        assert!(!busy(Some(crashed), Some((true, true)), 0));
        // The user reloads the crashed tab: a navigation is in flight.
        assert!(busy(Some(TabState { navigating: true, ..crashed }), Some((true, true)), 0));
        // A commit's cover waiting for the first frame: busy.
        assert!(busy(Some(TabState { covered: true, ..IDLE }), Some((true, true)), 0));
        // The scene is still another tab's: busy.
        assert!(busy(Some(crashed), Some((false, false)), 0));
        // No scene yet: busy.
        assert!(busy(Some(IDLE), None, 0));
        // A frame waits for its dma-buf fence: a signalled fence rings nothing, so the window
        // keeps refreshing until the compositor took it (the 100 ms deadline holds).
        assert!(busy(Some(IDLE), Some((true, false)), 1));
        assert!(busy(Some(crashed), Some((true, true)), 2));
    }
}

/// The display name of an engine slot.
/// The Settings option id `<group>:<engine>` (static, as option ids are).
pub fn engine_option(engine: &str, group: &str) -> &'static str {
    match (group, engine) {
        ("engine", "webkit") => "engine:webkit",
        ("engine", "chromium") => "engine:chromium",
        ("engine", "gecko") => "engine:gecko",
        ("engine", "fake") => "engine:fake",
        ("reopen", "webkit") => "reopen:webkit",
        ("reopen", "chromium") => "reopen:chromium",
        #[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, debug_assertions))))]
        ("reopen", "gecko") => "reopen:gecko",
        ("reopen", "fake") => "reopen:fake",
        ("engine", _) => "engine:other",
        _ => "reopen:other",
    }
}

pub fn engine_label(engine: &str) -> &'static str {
    match engine {
        "webkit" => "WebKit",
        "chromium" => "Chromium",
        "gecko" => "Gecko",
        "fake" => "the test engine",
        _ => "an unknown engine",
    }
}


#[cfg(all(test, target_os = "macos"))]
#[path = "gecko_tabs.rs"]
mod gecko_tabs;

#[cfg(all(target_os = "macos", any(feature = "preview-gecko", all(test, feature = "offline-gecko-reopen", debug_assertions))))]
#[path = "gecko_reopen.rs"]
mod gecko_reopen;

#[cfg(all(test, target_os = "macos"))]
#[path = "ime_tests.rs"]
mod ime_tests;

#[cfg(all(test, target_os = "macos"))]
pub use gecko_tabs::{ImeState, InputState, Motion, ZoomFrame, first_gecko_lifetime_ended, read_ime, type_fixture_marker};

#[cfg(all(test, target_os = "macos"))]
#[path = "gecko_pair_clock.rs"]
mod gecko_pair_clock;
#[cfg(all(test, target_os = "macos"))]
pub use gecko_pair_clock::PairClock;

#[cfg(test)]
mod split_choice_tests {
    use super::{TabId, choose_pair};

    #[test]
    fn prefer_the_original_page_without_reordering_the_sidebar() {
        let [a, b, c, d] = [1, 2, 3, 4].map(TabId);
        let tabs = [a, b, c, d];
        assert_eq!(choose_pair(&tabs, a, Some(d), |_| true), Some([a, d]));
        assert_eq!(choose_pair(&tabs, d, Some(a), |_| true), Some([a, d]));
        assert_eq!(choose_pair(&tabs, b, None, |id| id != c), Some([b, d]));
        assert_eq!(choose_pair(&tabs, d, None, |id| id != c), Some([b, d]));
    }

    #[test]
    fn never_substitute_an_unrelated_tab_for_an_ineligible_choice() {
        let [a, b, c] = [1, 2, 3].map(TabId);
        assert_eq!(choose_pair(&[a, b, c], a, Some(c), |id| id != c), None);
        assert_eq!(choose_pair(&[a, b], a, Some(c), |_| true), None);
        assert_eq!(choose_pair(&[a, b], a, None, |id| id != a), None);
        assert_eq!(choose_pair(&[a], a, None, |_| true), None);
    }
}
