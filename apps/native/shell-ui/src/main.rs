//! GPUI browser window. The packaged app opens one empty tab with address focus.
//! The default build uses system WebKit. The full build also requires the
//! pinned Gecko package and Chromium host. See scripts/native_app.py.
//! Standalone runs can use a test host, local fixtures and an explicit work directory.

use std::path::PathBuf;

use axio_shell_ui::chromium_store::{Store, ORIGINAL_HOST, previous};
use axio_shell_ui::engine::{Engine, EngineConfig, Host, NEW_TAB_URL};
use axio_shell_ui::fixtures::Fixtures;
use axio_shell_ui::model::layout;
use axio_shell_ui::ui::{self, Options, ShellView};
use gpui::{App, AppContext, Bounds, WindowBounds, WindowOptions, point, px, size};

struct Args {
    engine: String,
    build: Option<PathBuf>,
    build_id: String,
    fake_host: Option<PathBuf>,
    /// The Chromium host's app bundle (a second engine).
    chromium: Option<PathBuf>,
    work: PathBuf,
    dark: Option<bool>,
    metrics: Option<PathBuf>,
    drive: Vec<(u64, String)>,
    /// The fixture server's port (0: a free one).
    fixture_port: u16,
    /// `Contents` when this binary runs from the app bundle.
    bundle: Option<PathBuf>,
}

/// `Contents` of the app bundle this binary is in, if it is one with the engine host.
fn bundle_contents() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let contents = exe.parent()?.parent()?.to_path_buf();
    contents.join("Helpers/webkit-host/product/axio_wk_host").is_file().then_some(contents)
}

/// A malformed bundle must never fall back to another channel's data.
fn app_profile(contents: &std::path::Path) -> PathBuf {
    let home = PathBuf::from(std::env::var_os("HOME").expect("missing home directory"));
    let id = std::fs::read_to_string(contents.join("Resources/profile-id")).expect("missing profile id");
    let expected = if cfg!(feature = "preview-gecko") { "nl.axiosozo.browser.main" } else { "nl.axiosozo.browser.webkitdev" };
    assert!(home.is_absolute() && id.trim() == expected, "invalid Main profile");
    home.join("Library/Application Support").join(expected).join("Default")
}

fn parse() -> Args {
    let bundle = bundle_contents();
    let mut a = Args {
        engine: if cfg!(target_os = "macos") { "webkit".into() } else { "wpe".into() },
        build: None,
        build_id: String::new(),
        fake_host: None,
        chromium: None,
        work: if let Some(contents) = &bundle {
            app_profile(contents)
        } else {
            std::env::temp_dir().join(format!("axio-shell-ui-{}", std::process::id()))
        },
        dark: None,
        metrics: None,
        drive: Vec::new(),
        fixture_port: 0,
        bundle,
    };
    if let Some(contents) = &a.bundle {
        a.build = Some(contents.join("Helpers/webkit-host"));
        a.build_id = std::fs::read_to_string(contents.join("Resources/webkit-host-build-id")).unwrap_or_default().trim().to_owned();
        let chromium = contents.join("Helpers/chromium-host/AxioChromiumHost.app");
        if chromium.join("Contents/MacOS/AxioChromiumHost").is_file() {
            a.chromium = Some(chromium);
        }
    }
    let mut temporary = false;
    for arg in std::env::args().skip(1) {
        let (k, v) = arg.split_once('=').unwrap_or((arg.as_str(), ""));
        if a.bundle.is_some() && matches!(k, "--build" | "--build-id" | "--engine" | "--chromium" | "--fake-host") {
            eprintln!("packaged engines cannot be overridden");
            std::process::exit(2);
        }
        match k {
            "--engine" => a.engine = v.into(),
            "--build" => a.build = Some(v.into()),
            "--build-id" => a.build_id = v.into(),
            "--fake-host" => a.fake_host = Some(v.into()),
            "--chromium" => a.chromium = Some(v.into()),
            "--work" => {
                a.work = v.into();
                temporary = true;
            }
            "--theme" => a.dark = Some(v == "dark"),
            "--metrics" => a.metrics = Some(v.into()),
            "--fixture-port" => a.fixture_port = v.parse().unwrap_or_else(|_| panic!("--fixture-port={v}: a port number")),
            // Lines "DELAY_MS KEY KEY ...": keystrokes sent through the window's dispatch.
            "--drive" => {
                let text = std::fs::read_to_string(v).unwrap_or_else(|e| panic!("--drive={v}: {e}"));
                a.drive = text
                    .lines()
                    .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
                    .filter_map(|l| l.trim().split_once(' ').and_then(|(d, k)| Some((d.parse().ok()?, k.to_owned()))))
                    .collect();
            }
            // What LaunchServices may add for an app started from Finder (older macOS).
            _ if a.bundle.is_some() && k.starts_with("-psn_") => {}
            _ => {
                eprintln!("unknown argument {arg}");
                std::process::exit(2);
            }
        }
    }
    if a.bundle.is_some() {
        // Test flags may never drive a persistent profile or replace its hosts.
        if temporary {
            assert!(a.work.canonicalize().as_ref().ok() == Some(&a.work) && a.work.is_dir()
                && a.work.read_dir().expect("test profile").next().is_none(), "expected an empty test directory");
        } else {
            assert!(a.drive.is_empty() && a.metrics.is_none() && a.fixture_port == 0, "test mode needs --work");
        }
    }
    a
}

// A known host may only open its own data. Keep the 749 pin, profile and
// Keychain account separate when the user explicitly selects Updated.
fn chromium_component(args: &Args, app: &std::path::Path) -> Result<(PathBuf, Option<Store>), String> {
    let Some(contents) = &args.bundle else { return Ok((app.into(), None)) };
    let legacy = contents.join("Helpers/chromium-749/AxioChromiumHost.app");
    let original = previous(&args.work, Store::Original)?;
    let selection = Store::read(&args.work)?;
    let has_749 = original.as_deref() == Some(ORIGINAL_HOST);
    if selection == Store::Updated && !has_749 {
        return Err("Cannot verify the original 749 storage alongside the updated one".into());
    }
    let component = if has_749 && selection == Store::Original { legacy } else { app.into() };
    let expected = if selection == Store::Updated { previous(&args.work, selection)? } else { original };
    // Existing 761 and 763 stores belong to the same signed component.
    // A fresh profile gets the current component. Never change identity in place.
    let prior = contents.join("Helpers/chromium-761/AxioChromiumHost.app");
    let component = if expected.as_deref() == Some("chromium-mac-c25ed67010bf") && prior.is_dir() {
        prior
    } else { component };
    let id = std::fs::read_to_string(component.join("Contents/Resources/axio-build-id")).map_err(|e| e.to_string())?;
    if expected.is_some_and(|id_before| id.trim() != id_before) {
        return Err("This Preview does not contain the Chromium host for this storage".into());
    }
    Ok((component, has_749.then_some(selection)))
}

fn main() {
    #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
    if std::env::args_os().skip(1).eq(["--verify-gecko-package"]) {
        match native_engine::gecko_preview::verify_package() {
            Ok(digest) => println!("{digest}"),
            Err(error) => {
                eprintln!("Gecko package refused: {error}");
                std::process::exit(1)
            }
        }
        return;
    }
    let mut args = parse();
    // A lab run always gets a newly created work directory beside its own metrics.
    // The normal Preview profile is never eligible for screenshots or test clicks.
    let lab = args.fixture_port == 18080 && args.metrics.is_some() && args.drive.iter().any(|(_, k)| k.starts_with("shot:"));
    if lab {
        let path = args.metrics.as_ref().unwrap().with_extension("lab");
        std::fs::create_dir(&path).expect("a new, isolated test directory");
        args.work = path;
    }
    let fixtures = Fixtures::start_on(args.fixture_port).expect("fixture server");
    // Which engine asked for each fixture page (`whoami.localhost`): kept next to the profile.
    std::fs::create_dir_all(&args.work).expect("profile directory");
    let _owner = if args.bundle.is_some() {
        use std::os::unix::fs::OpenOptionsExt;
        let lock = std::fs::OpenOptions::new().create(true).write(true).truncate(false)
            .mode(0o600).custom_flags(libc::O_NOFOLLOW).open(args.work.join(".owner")).expect("profile lock");
        lock.try_lock().expect("profile already in use");
        Some(lock)
    } else { None };
    axio_shell_ui::fixtures::log_to(args.work.join("fixtures.log"));
    let app = args.bundle.is_some();
    let pages: Vec<String> = if app {
        vec![NEW_TAB_URL.to_owned()]
    } else {
        ["alice", "bob", "carol", "dave", "erin"].iter().map(|l| fixtures.url(l)).collect()
    };
    let host = match args.engine.as_str() {
        "webkit" => Host::WebKitMac {
            build: args.build.clone().expect("--build=DIR (native/webkit-host/mac-remote/build.sh DIR)"),
            build_id: if args.build_id.is_empty() { "webkit-mac-dev".into() } else { args.build_id.clone() },
        },
        "wpe" => Host::WpeLinux {
            build: args.build.clone().expect("--build=DIR (native/webkit-host/linux-v2/build.sh DIR ID)"),
            build_id: args.build_id.clone(),
        },
        _ => Host::Fake {
            binary: args.fake_host.clone().unwrap_or_else(|| {
                std::env::current_exe().unwrap().parent().unwrap().join("axio-fake-host")
            }),
        },
    };
    let port = fixtures.port;
    // Settings > About: what this copy is (the bundle's build-info.txt: "Name: value" lines).
    let mut about: Vec<(String, String)> = vec![("Version".into(), env!("CARGO_PKG_VERSION").into())];
    if let Some(contents) = &args.bundle {
        let info = std::fs::read_to_string(contents.join("Resources/build-info.txt")).unwrap_or_default();
        about.extend(info.lines().filter_map(|l| l.split_once(": ").map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))));
    } else {
        about.push(("Build".into(), "development run".into()));
    }
    about.push(("Profile folder".into(), args.work.display().to_string()));
    if args.engine == "webkit" {
        about.push(("WebKit host".into(), format!("{} (strict sandbox)", args.build_id)));
    }
    // The second engine: its build id is the one the pin names and its hello must say.
    let mut extra = Vec::new();
    let mut chromium_store = None;
    if let Some(requested) = &args.chromium {
        let (app, choice) = chromium_component(&args, requested).unwrap_or_else(|reason| {
            eprintln!("Chromium startup refused before writing profile metadata: {reason}");
            std::process::exit(1)
        });
        chromium_store = choice;
        if app != *requested {
            let note = if choice == Some(Store::Original) {
                "Chromium 749 · original profile host, no page menu"
            } else {
                "Chromium 761 · retained host for existing site data"
            };
            about.push(("Compatibility".into(), note.into()));
        }
        match std::fs::read_to_string(app.join("Contents/Resources/axio-build-id")) {
            Ok(id) => {
                let build_id = id.trim().to_owned();
                about.push(("Chromium host".into(), format!("{build_id} (Chromium's sandbox for its renderer and helpers)")));
                extra.push(Host::ChromiumMac { app: app.clone(), build_id, test: false, store: choice.unwrap_or(Store::Original) });
            }
            Err(e) => {
                eprintln!("axio-shell-ui: Chromium host {}: no build id ({e}); Chromium is not available", app.display());
                about.push(("Chromium host".into(), format!("not available: no build id in {}", app.display())));
            }
        }
    }
    #[cfg(all(target_os = "macos", feature = "preview-gecko"))]
    if args.bundle.is_some() && args.engine == "webkit" {
        native_engine::gecko_preview::manifest().unwrap_or_else(|reason| {
            eprintln!("Gecko Preview package refused: {reason}");
            std::process::exit(1)
        });
        extra.push(Host::GeckoMac);
        about.push(("Gecko host".into(), "161.0.1 (sandboxed, separate profile)".into()));
    }
    // The installed app: the browser's default search. Development runs: the fixture's.
    // An explicit fixture run uses local search so the test never contacts a provider.
    let local_search = args.fixture_port != 0 && !args.drive.is_empty();
    let search = if app && !local_search { String::new() } else { fixtures.search_template() };
    gpui_platform::application().run(move |cx: &mut App| {
        ui::bind_keys(cx);
        // Closing the window ends the browser (and its engine hosts with it).
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(layout::WINDOW_W), px(layout::WINDOW_H)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(if app { "AxioSozo Native" } else { "AxioSozo" }.into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(14.), px(14.))),
                }),
                ..Default::default()
            },
            move |window, cx| {
                let scale_120 = (window.scale_factor() * 120.0).round() as u32;
                let config = EngineConfig {
                    host,
                    work: args.work.clone(),
                    content: layout::content_size(),
                    scale_120,
                    pages,
                    search_template: search,
                    loopback_port: Some(port),
                    soft: false,
                    extra,
                };
                let engine = match Engine::start(&config) {
                    Ok(e) => e,
                    Err(e) => {
                        eprintln!("engine: {e}");
                        std::process::exit(1);
                    }
                };
                let opts = Options { auto_tick: true, dark: args.dark, metrics: args.metrics.clone(), drive: args.drive.clone(), start_in_address: app, lab, about, chromium_store };
                cx.new(|cx| ShellView::new(engine, opts, window, cx))
            },
        )
        .detach();
        cx.activate(true);
    });
}
