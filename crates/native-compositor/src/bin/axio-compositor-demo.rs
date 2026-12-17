//! A demo of the compositor over the fake engine host (test build: the supervisor allows
//! test hosts). Two tabs navigate and take turns being selected, so the cover, the address
//! line and the frames can be watched.
//!
//!   axio-compositor-demo [--headless <dir>] [--seconds N]
//!
//! Without `--headless`: an NSWindow on macOS, a Wayland toplevel on Linux (needs an
//! on-screen session). With
//! `--headless <dir>` (any platform): renders offscreen and writes a PPM of the window every
//! second into `<dir>`. The fake host must be next to this binary (`cargo build -p
//! native-engine -p native-compositor`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use native_compositor::scene::Geometry;
use native_compositor::{Backend, Compositor, Config};
use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::Presentation;
use native_engine::supervisor::write_pin;
use native_engine::{HostSpec, SlotKey, SupervisorConfig};
use native_shell::{NavCause, Shell, ShellConfig};

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut headless, mut seconds) = (None::<PathBuf>, 20u64);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--headless" => headless = args.next().map(PathBuf::from),
            "--seconds" => seconds = args.next().and_then(|v| v.parse().ok()).unwrap_or(seconds),
            _ => {
                eprintln!("usage: axio-compositor-demo [--headless <dir>] [--seconds N]");
                std::process::exit(2);
            }
        }
    }
    let exe = std::env::current_exe().expect("exe");
    let fake = exe.parent().unwrap().join("axio-fake-host");
    assert!(fake.exists(), "{} is missing: cargo build -p native-engine", fake.display());
    let work = std::env::temp_dir().join(format!("axio-compositor-demo-{}", std::process::id()));
    let root = work.join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::copy(&fake, root.join("axio-fake-host")).unwrap();
    let pin = work.join("pin.json");
    let arguments = ["--scenario", "good", "--heartbeat-ms", "200", "--presentation", "frames"];
    let files = ProfileFiles { remove: vec![], write: Default::default() };
    write_pin(
        &pin,
        "fake",
        Variant::Test,
        "fake-1",
        std::slice::from_ref(&root),
        (0, "axio-fake-host"),
        &arguments,
        &[],
        &files,
    )
    .unwrap();
    let config = ShellConfig {
        supervisor: SupervisorConfig { allow_test_hosts: true, surface_channels: true, ..SupervisorConfig::default() },
        ..ShellConfig::default()
    };
    let mut shell = Shell::new(config);
    let slot = SlotKey { engine: "fake".into(), identity: 1 };
    let spec = HostSpec {
        pin,
        profile: work.join("profile"),
        require_sandbox: false,
        presentation: Presentation::Frames,
        log: Some(work.join("host.log")),
    };
    shell.configure_slot(slot.clone(), spec);
    let geometry = Geometry { width: 900, height: 600, scale_120: if headless.is_some() { 120 } else { 240 } };
    let backend = make_backend(&geometry, headless.is_some());
    let mut c = Compositor::new(backend.0, Config { geometry, ..Config::default() }, &mut shell);
    let mut window = backend.1;
    eprintln!("backend {}, remote layer {:?}", c.backend_name(), c.remote_layer());

    let a = shell.open_tab(slot.clone(), "https://a.test/", NavCause::User, true).unwrap();
    let b = shell.open_tab(slot, "https://b.test/", NavCause::User, false).unwrap();
    c.select(&mut shell, a);
    let start = Instant::now();
    let (mut next_nav, mut next_switch, mut next_shot, mut n) = (2u64, 5u64, 1u64, 0u64);
    while start.elapsed() < Duration::from_secs(seconds) {
        if !pump(&mut window) {
            break;
        }
        c.frame(&mut shell);
        let t = start.elapsed().as_secs();
        if t >= next_nav {
            next_nav += 3;
            n += 1;
            let tab = c.selected().unwrap_or(a);
            // Every other navigation is slow: the frame comes 600 ms after first_paint.
            let delay = if n % 2 == 0 { 600 } else { 0 };
            shell.test_command(tab, native_engine::Command::Test(serde_json::json!({"surface": {"delay_ms": delay}})));
            let _ = shell.navigate(tab, &format!("https://page{n}.test/path/{n}"), NavCause::User);
        }
        if t >= next_switch {
            next_switch += 5;
            let next = if c.selected() == Some(a) { b } else { a };
            c.select(&mut shell, next);
        }
        if let (Some(dir), true) = (&headless, t >= next_shot) {
            next_shot += 1;
            if let Some(image) = c.readback() {
                write_ppm(&image, &dir.join(format!("frame-{t:03}.ppm")));
            }
        }
        c.wait(Duration::from_millis(4));
    }
    eprintln!("timing {}", c.timing().summary().json());
    eprintln!("stats {:?}", c.stats());
}

fn write_ppm(image: &native_compositor::Image, path: &Path) {
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let mut out = format!("P6\n{} {}\n255\n", image.width, image.height).into_bytes();
    for px in &image.pixels {
        out.extend_from_slice(&[(px >> 16) as u8, (px >> 8) as u8, *px as u8]);
    }
    let _ = std::fs::write(path, out);
}

#[cfg(target_os = "macos")]
type Window = Option<*mut native_compositor::mac::CaLayer>;
#[cfg(target_os = "linux")]
type Window = Option<*mut native_compositor::wayland::Wayland>;

#[cfg(target_os = "macos")]
fn make_backend(geometry: &Geometry, headless: bool) -> (Box<dyn Backend>, Window) {
    if !headless {
        native_compositor::mac::app_init();
    }
    let mut layer = Box::new(native_compositor::mac::CaLayer::new(geometry, headless).expect("CALayer backend"));
    let window = (!headless).then_some(&mut *layer as *mut native_compositor::mac::CaLayer);
    (layer, window)
}

#[cfg(target_os = "macos")]
fn pump(window: &mut Window) -> bool {
    match window {
        // SAFETY: the backend lives in the compositor for the whole loop; only this thread
        // (the main thread) touches it.
        Some(layer) => unsafe { (**layer).pump(1.0 / 240.0) },
        None => true,
    }
}

#[cfg(target_os = "linux")]
fn make_backend(geometry: &Geometry, headless: bool) -> (Box<dyn Backend>, Window) {
    if headless {
        return (Box::new(native_compositor::headless::SoftHeadless::new(geometry)), None);
    }
    let mut window = match native_compositor::wayland::Wayland::new(geometry, "AxioSozo Native") {
        Ok(window) => Box::new(window),
        Err(reason) => {
            eprintln!("{reason} (use --headless <dir> without a Wayland session)");
            std::process::exit(2);
        }
    };
    let pointer = &mut *window as *mut native_compositor::wayland::Wayland;
    (window, Some(pointer))
}

#[cfg(target_os = "linux")]
fn pump(window: &mut Window) -> bool {
    match window {
        // SAFETY: the backend lives in the compositor for the whole loop; only this thread
        // touches it.
        Some(w) => unsafe { (**w).open() },
        None => true,
    }
}
