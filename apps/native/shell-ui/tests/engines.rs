//! Two engines in one window: each tab runs in the engine it was opened in, new tabs follow
//! the saved choice (kept across a restart), a tab reopens in the other engine with its
//! address only, each engine has its own pin, log and profile folder, and a saved engine this
//! copy cannot run is said, not hidden.
//!
//!   cargo build -p native-engine --bin axio-fake-host
//!   cargo test --test engines
//!
//! The ignored test runs the real Chromium host (its test build) next to the fake host and
//! checks which engine loaded each page from the engine's own requests (User-Agent,
//! Sec-CH-UA) and its page script, not from the shell's record:
//!
//!   AXIO_CEF_APP=<test out>/AxioChromiumHost.app cargo test --test engines -- --ignored --nocapture

#![allow(irrefutable_let_patterns)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axio_shell_ui::content::Content;
use axio_shell_ui::engine::{Engine, EngineConfig, Host};
use axio_shell_ui::fixtures::{self, Fixtures};
use axio_shell_ui::model::layout;
use native_shell::TabId;

fn fake_host() -> PathBuf {
    if let Ok(p) = std::env::var("AXIO_FAKE_HOST") {
        return p.into();
    }
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().parent().unwrap().join("axio-fake-host")
}

fn scratch(name: &str) -> PathBuf {
    let work = std::env::temp_dir().join(format!("axio-shell-ui-engines-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    work
}

fn start(work: &Path, host: Host, extra: Vec<Host>, pages: &[&str], port: Option<u16>) -> Engine {
    Engine::start(&EngineConfig {
        host,
        work: work.to_path_buf(),
        content: layout::content_size(),
        scale_120: 120,
        pages: pages.iter().map(|s| s.to_string()).collect(),
        search_template: "http://search.localhost:1/?q={query}".into(),
        loopback_port: port,
        soft: true,
        extra,
    })
    .expect("engine")
}

fn fakes(two: bool) -> (Host, Vec<Host>) {
    let extra = if two { vec![Host::FakeAs { binary: fake_host(), engine: "chromium" }] } else { vec![] };
    (Host::Fake { binary: fake_host() }, extra)
}

/// Ticks like the window does, marking every composed image painted.
fn until(e: &mut Engine, secs: f64, what: &str, mut f: impl FnMut(&Engine) -> bool) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while !f(e) {
        e.tick();
        if let Content::Image(shared) = e.content()
            && let Some((txn, _)) = shared.latest.lock().unwrap().as_ref()
        {
            shared.painted.fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
        }
        if Instant::now() > end {
            let logs: Vec<String> = ["host.log", "host-chromium.log"]
                .iter()
                .map(|f| {
                    let text = std::fs::read_to_string(e.work().join(f)).unwrap_or_default();
                    let tail: Vec<&str> = text.lines().rev().take(30).collect();
                    format!("--- {f}\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n"))
                })
                .collect();
            panic!(
                "timed out: {what}\nevents: {:#?}\ntabs: {:#?}\nerrors: {:?}\n{}",
                &e.events[e.events.len().saturating_sub(20)..],
                e.tabs(),
                e.errors(),
                logs.join("\n")
            );
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn engine_of(e: &Engine, tab: TabId) -> String {
    e.tabs().into_iter().find(|t| t.id == tab).map(|t| t.engine).unwrap_or_default()
}

#[test]
fn each_tab_runs_in_its_engine_and_the_choice_for_new_tabs_is_kept() {
    let work = scratch("two");
    let (host, extra) = fakes(true);
    let mut e = start(&work, host, extra, &["https://alice.test/"], None);
    assert_eq!(e.engines(), vec!["fake", "chromium"]);
    assert_eq!(e.engine_name(), "fake", "nothing saved: the first engine");
    let a = e.tabs()[0].id;
    until(&mut e, 10.0, "alice", |e| e.address().is_some_and(|v| v.text == "https://alice.test/"));
    assert_eq!(engine_of(&e, a), "fake");

    // Settings' list: the two engines of this window can be chosen, Gecko cannot.
    let choices = e.engine_choices();
    let find = |n: &str| choices.iter().find(|c| c.option == format!("engine:{n}")).cloned().unwrap();
    assert_eq!(find("chromium").unavailable, None);
    assert_eq!(find("fake").unavailable, None);
    assert!(find("gecko").unavailable.is_some());
    assert_eq!(find("chromium").reopen, Some("reopen:chromium"));
    assert_eq!(find("fake").reopen, None, "the tab on screen already runs in it");

    // New tabs in Chromium from now on, saved.
    e.set_default_engine("chromium").unwrap();
    let b = e.new_tab(true).unwrap();
    assert_eq!(engine_of(&e, b), "chromium");
    assert!(e.browser().tab(b).unwrap().binding.is_none(), "start tab must stay cold");
    e.edit_address("https://first.test/");
    e.submit_address().unwrap();
    until(&mut e, 10.0, "the chromium tab's host", |e| e.tabs().iter().any(|t| t.id == b && !t.covered));
    assert!(e.browser().tab(b).unwrap().binding.is_some());
    assert_eq!(e.address().unwrap().text, "https://first.test/");
    let saved = std::fs::read_to_string(work.join("settings.json")).unwrap();
    assert!(saved.contains("\"default_engine\": \"chromium\"") || saved.contains("\"default_engine\":\"chromium\""), "{saved}");
    assert!(e.set_default_engine("gecko").unwrap_err().contains("not available"));
    assert_eq!(e.engine_name(), "chromium", "a refused choice changes nothing");

    // Each engine: its own pin, log and profile folder.
    let w = std::fs::canonicalize(&work).unwrap();
    for f in ["pin.json", "pin-chromium.json", "host.log", "host-chromium.log"] {
        assert!(w.join(f).exists(), "{f}");
    }
    let pin = std::fs::read_to_string(w.join("pin-chromium.json")).unwrap();
    assert!(pin.contains("\"chromium\""), "{pin}");

    // Reopen alice's tab in Chromium: its address only, in its place, on screen; the old
    // tab is gone.
    e.select(a).unwrap();
    let r = e.reopen_in("chromium").unwrap();
    let tabs: Vec<TabId> = e.tabs().iter().map(|t| t.id).collect();
    assert_eq!(tabs, vec![r, b]);
    assert_eq!(engine_of(&e, r), "chromium");
    until(&mut e, 10.0, "alice in chromium", |e| e.address().is_some_and(|v| v.text == "https://alice.test/"));
    assert!(e.reopen_in("chromium").unwrap_err().contains("already runs"));
    assert!(e.reopen_in("gecko").is_err());
    assert_eq!(e.tabs().len(), 2, "a refused reopen changes nothing");
    drop(e);

    // A restart: the choice holds.
    let (host, extra) = fakes(true);
    let mut e = start(&work, host, extra, &["https://bob.test/"], None);
    assert_eq!(e.engine_name(), "chromium");
    let t = e.tabs()[0].id;
    assert_eq!(engine_of(&e, t), "chromium");
    until(&mut e, 10.0, "bob", |e| e.address().is_some_and(|v| v.text == "https://bob.test/"));
    drop(e);

    // A copy without Chromium: the saved choice is said, not hidden; tabs open in the first
    // engine; the saved choice stays for a copy that has it.
    let (host, extra) = fakes(false);
    let e = start(&work, host, extra, &["https://bob.test/"], None);
    assert_eq!(e.engine_name(), "fake");
    let note = e.default_note().expect("said").to_owned();
    assert!(note.contains("Chromium was chosen") && note.contains("cannot run it"), "{note}");
    assert!(e.engine_choices().iter().any(|c| c.option == "engine:chromium" && c.unavailable.is_some()));
    let saved = std::fs::read_to_string(work.join("settings.json")).unwrap();
    assert!(saved.contains("chromium"), "{saved}");
    eprintln!("ENGINES {}", serde_json::json!({"note": note, "tabs": format!("{:?}", e.tabs())}));
}

// ---- the real hosts ----

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// libsystem: nonzero when `pid` runs in a sandbox (`operation` NULL, type 0: none).
    fn sandbox_check(pid: libc::pid_t, operation: *const libc::c_char, kind: libc::c_int, ...) -> libc::c_int;
}

/// Every process under this one: (pid, command, sandboxed).
#[cfg(target_os = "macos")]
fn descendants() -> Vec<(i32, String, bool)> {
    let out = std::process::Command::new("ps").args(["-axo", "pid=,ppid=,comm="]).output().unwrap();
    let rows: Vec<(i32, i32, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let ppid = it.next()?.parse().ok()?;
            Some((pid, ppid, it.collect::<Vec<_>>().join(" ")))
        })
        .collect();
    let mut ours = vec![std::process::id() as i32];
    let mut found = Vec::new();
    let mut i = 0;
    while i < ours.len() {
        let p = ours[i];
        for (pid, ppid, comm) in &rows {
            if *ppid == p && !ours.contains(pid) {
                ours.push(*pid);
                let name = comm.rsplit('/').next().unwrap_or(comm).to_owned();
                if name == "ps" {
                    continue; // this function's own `ps`, gone by now
                }
                // sandbox_check answers nonzero for a pid that no longer exists too: only a
                // process alive before and after the check counts.
                let alive = || unsafe { libc::kill(*pid, 0) } == 0;
                let sandboxed = alive() && unsafe { sandbox_check(*pid, std::ptr::null(), 0) } == 1 && alive();
                found.push((*pid, name, sandboxed));
            }
        }
        i += 1;
    }
    found
}

#[cfg(target_os = "macos")]
fn requests_for(path: &str) -> Vec<&'static str> {
    fixtures::requests().iter().filter(|r| r.path == path).map(|r| fixtures::engine_of(&r.user_agent, &r.ch_ua)).collect()
}

#[cfg(target_os = "macos")]
fn title_of(e: &Engine, tab: TabId) -> String {
    e.tabs().into_iter().find(|t| t.id == tab).map(|t| t.title).unwrap_or_default()
}

/// The real Chromium host (its test build) next to the fake host, headless: which engine
/// loaded each page is read from the requests the fixture server got and from the page's
/// own script. (The WebKit host shows through the remote layer, which needs the window's
/// content view: the app run checks WebKit and Chromium together, `whoami` in the app.)
#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs AXIO_CEF_APP (the Chromium host's test build)"]
fn the_real_chromium_host_loads_what_the_window_says_it_does() {
    let cef = PathBuf::from(std::env::var("AXIO_CEF_APP").expect("AXIO_CEF_APP"));
    let cef_id = std::fs::read_to_string(cef.join("Contents/Resources/axio-build-id")).unwrap().trim().to_owned();
    let f = Fixtures::start().unwrap();
    let url = |p: &str| format!("http://whoami.localhost:{}/{p}", f.port);
    let hosts = || (Host::Fake { binary: fake_host() }, vec![Host::ChromiumMac { app: cef.clone(), build_id: cef_id.clone(), test: true, store: axio_shell_ui::chromium_store::Store::Original }]);
    let work = scratch("real");
    let mut steps: Vec<serde_json::Value> = Vec::new();
    let mut step = |what: &str, v: serde_json::Value| {
        eprintln!("REAL {what}: {v}");
        steps.push(serde_json::json!({"step": what, "seen": v}));
    };

    // Open: a tab of the first engine (nothing saved yet).
    let (host, extra) = hosts();
    let mut e = start(&work, host, extra, &["https://alice.test/w1"], None);
    let w1 = e.tabs()[0].id;
    until(&mut e, 10.0, "w1", |e| e.address().is_some_and(|v| v.text == "https://alice.test/w1"));
    assert_eq!(engine_of(&e, w1), "fake");
    assert!(descendants().iter().all(|p| p.1 != "AxioChromiumHost"), "no Chromium host before a Chromium tab");

    // New tab in Chromium (the saved choice from now on).
    e.set_default_engine("chromium").unwrap();
    let c1 = e.open(&url("c1"), true).unwrap();
    until(&mut e, 60.0, "c1 titled", |e| title_of(e, c1).contains("· js"));
    assert_eq!(requests_for("/c1"), vec!["chromium"]);
    assert_eq!(title_of(&e, c1), "whoami chromium · js chromium");
    let ua = fixtures::requests().iter().find(|r| r.path == "/c1").map(|r| (r.user_agent.clone(), r.ch_ua.clone())).unwrap();
    let procs = descendants();
    step("new chromium tab", serde_json::json!({"requests": requests_for("/c1"), "title": title_of(&e, c1), "user_agent": ua.0, "sec_ch_ua": ua.1, "processes": format!("{procs:?}")}));
    assert!(procs.iter().any(|p| p.1 == "AxioChromiumHost"), "the Chromium host runs: {procs:?}");
    let renderers: Vec<_> = procs.iter().filter(|p| p.1.contains("Renderer")).collect();
    assert!(!renderers.is_empty() && renderers.iter().all(|p| p.2), "Chromium's renderers run sandboxed: {procs:?}");

    // Reload the Chromium tab: a second request, from Chromium.
    e.reload().unwrap();
    until(&mut e, 30.0, "c1 reloaded", |_| requests_for("/c1").len() == 2);
    assert_eq!(requests_for("/c1"), vec!["chromium", "chromium"]);
    step("reload", serde_json::json!({"requests": requests_for("/c1")}));

    // Back and Forward in Chromium (the host's `history` command).
    let c2 = url("c2");
    e.browser_mut().shell_mut().navigate(c1, &c2, native_shell::NavCause::User).unwrap();
    until(&mut e, 30.0, "c2", |e| e.address().is_some_and(|v| v.text == c2));
    e.history(true).unwrap();
    until(&mut e, 30.0, "back to c1", |e| e.address().is_some_and(|v| v.text == url("c1")));
    e.history(false).unwrap();
    until(&mut e, 30.0, "forward to c2", |e| e.address().is_some_and(|v| v.text == c2));
    step("back and forward", serde_json::json!({"c1": requests_for("/c1"), "c2": requests_for("/c2")}));

    let icon_tab = e.open(&url("pointer"), true).unwrap();
    until(&mut e, 15.0, "Chromium fixture favicon", |e| e.browser().tab(icon_tab).unwrap().favicon.is_some());
    let icon = e.browser().tab(icon_tab).unwrap().favicon.as_ref().unwrap();
    assert_eq!(&icon[..4], &[138, 33, 225, 255]);
    assert_eq!(&icon[60..64], &[55, 127, 26, 255]);
    e.browser_mut().shell_mut().navigate(icon_tab, &url("no-icon"), native_shell::NavCause::User).unwrap();
    until(&mut e, 15.0, "new document", |e| e.address().is_some_and(|v| v.text == url("no-icon")));
    assert!(e.browser().tab(icon_tab).unwrap().favicon.is_none());
    e.close(icon_tab).unwrap();

    // Cross-engine: the first tab reopened in Chromium loads its address there (only that).
    e.select(w1).unwrap();
    let w1c = e.reopen_in("chromium").unwrap();
    assert_eq!(engine_of(&e, w1c), "chromium");
    until(&mut e, 30.0, "w1 in chromium", |e| e.address().is_some_and(|v| v.text == "https://alice.test/w1"));
    assert!(!e.tabs().iter().any(|t| t.id == w1), "the old tab closed");
    // And back to the first engine.
    let back = e.reopen_in("fake").unwrap();
    assert_eq!(engine_of(&e, back), "fake");
    step("reopen across engines", serde_json::json!({"tabs": format!("{:?}", e.tabs().iter().map(|t| (t.id.0, t.engine.clone())).collect::<Vec<_>>())}));

    // Close every Chromium tab, then the window: no host process outlives it.
    for t in e.tabs().iter().filter(|t| t.engine == "chromium").map(|t| t.id).collect::<Vec<_>>() {
        e.close(t).unwrap();
    }
    step("close", serde_json::json!({"tabs": e.tabs().len()}));
    drop(e);
    let left = Instant::now() + Duration::from_secs(20);
    while !descendants().is_empty() && Instant::now() < left {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(descendants().is_empty(), "no host process outlives the window: {:?}", descendants());

    // Restart: the saved choice (Chromium) holds; each engine has its own profile folder.
    let (host, extra) = hosts();
    let mut e = start(&work, host, extra, &[&url("r1")], None);
    assert_eq!(e.engine_name(), "chromium");
    let r1 = e.tabs()[0].id;
    until(&mut e, 60.0, "r1 titled", |e| title_of(e, r1).contains("· js"));
    assert_eq!(requests_for("/r1"), vec!["chromium"]);
    let w = std::fs::canonicalize(&work).unwrap();
    assert!(w.join("profile-chromium").is_dir(), "Chromium's own profile folder");
    step("restart", serde_json::json!({"default": e.engine_name(), "requests": requests_for("/r1"), "title": title_of(&e, r1)}));
    drop(e);
    eprintln!("REAL-REPORT {}", serde_json::json!(steps));
    if let Ok(path) = std::env::var("AXIO_REAL_REPORT") {
        let _ = std::fs::write(path, serde_json::to_string_pretty(&steps).unwrap());
    }
}

/// The Chromium host as the first engine: the supervisor then runs with the product's tree
/// and confinement policies (as in the app, where WebKit is first), not the development
/// ones the fake host brings.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs AXIO_CEF_APP (the Chromium host's test build)"]
fn the_real_chromium_host_runs_under_the_product_policies() {
    let cef = PathBuf::from(std::env::var("AXIO_CEF_APP").expect("AXIO_CEF_APP"));
    let cef_id = std::fs::read_to_string(cef.join("Contents/Resources/axio-build-id")).unwrap().trim().to_owned();
    let f = Fixtures::start().unwrap();
    let url = format!("http://whoami.localhost:{}/p1", f.port);
    let work = scratch("policy");
    let mut e = start(&work, Host::ChromiumMac { app: cef.clone(), build_id: cef_id, test: true, store: axio_shell_ui::chromium_store::Store::Original }, vec![], &[&url], None);
    let t = e.tabs()[0].id;
    until(&mut e, 60.0, "p1 titled", |e| title_of(e, t).contains("· js"));
    assert_eq!(requests_for("/p1"), vec!["chromium"]);
    eprintln!("POLICY {}", serde_json::json!({"events": e.events, "procs": format!("{:?}", descendants())}));
}
