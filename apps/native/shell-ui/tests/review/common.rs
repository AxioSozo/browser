//! Shared harness of the review probes (a copy of tests/ui.rs's `Fx`, plus helpers to make
//! the fake host act like a page: a navigation nobody typed, a title the page chose).
#![allow(dead_code, irrefutable_let_patterns)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use axio_shell_ui::content::Content;
use axio_shell_ui::engine::{Engine, EngineConfig, Host};
use axio_shell_ui::model::layout;
use axio_shell_ui::ui::{self, Options, ShellView};
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use native_shell::TabId;
use serde_json::{Value, json};

pub const CMD: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };
pub const PAGES: [&str; 4] = ["https://alice.test/", "https://bob.test/", "https://carol.test/", "https://dave.test/"];

pub fn fake_host() -> PathBuf {
    if let Ok(p) = std::env::var("AXIO_FAKE_HOST") {
        return p.into();
    }
    let exe = std::env::current_exe().unwrap();
    let p = exe.parent().unwrap().parent().unwrap().join("axio-fake-host");
    assert!(p.exists(), "{} missing: cargo build -p native-engine --bin axio-fake-host", p.display());
    p
}

pub struct Fx<'a> {
    pub view: Entity<ShellView>,
    pub cx: &'a mut VisualTestContext,
}

pub fn setup<'a>(cx: &'a mut TestAppContext, name: &str) -> Fx<'a> {
    cx.update(ui::bind_keys);
    let work = std::env::temp_dir().join(format!("axio-shell-ui-review-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let config = EngineConfig {
        host: Host::Fake { binary: fake_host() },
        work,
        content: layout::content_size(),
        scale_120: 120,
        pages: PAGES.iter().map(|s| s.to_string()).collect(),
        search_template: "http://search.localhost:1/?q={query}".into(),
        loopback_port: None,
        soft: true,
        extra: Vec::new(),
    };
    let engine = Engine::start(&config).expect("engine");
    let (view, cx) = cx.add_window_view(|window, cx| ShellView::new(engine, Options::default(), window, cx));
    let mut fx = Fx { view, cx };
    fx.until(10.0, "first tab shown uncovered", |v, _| {
        let tabs = v.engine().tabs();
        let committed = v.engine().address().is_some_and(|a| a.text == PAGES[0]);
        (committed && tabs.len() == 4 && !tabs[0].covered).then_some(())
    });
    fx
}

impl Fx<'_> {
    /// One refresh, as tests/ui.rs does it. Returns the delay the window would sleep next.
    pub fn pump(&mut self) -> Duration {
        let delay = self.view.update(self.cx, |v, cx| v.pump(cx));
        self.cx.run_until_parked();
        self.mark_painted();
        delay
    }

    pub fn mark_painted(&mut self) {
        self.view.update(self.cx, |v, _| {
            if let (Content::Image(shared), Some(txn)) = (v.engine().content(), v.drawn_txn()) {
                shared.painted.fetch_max(txn, std::sync::atomic::Ordering::AcqRel);
            }
        });
    }

    pub fn until<T>(&mut self, secs: f64, what: &str, mut f: impl FnMut(&ShellView, &gpui::App) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        loop {
            self.pump();
            let got = self.view.update(self.cx, |v, cx| f(v, cx));
            if let Some(v) = got {
                return v;
            }
            if Instant::now() > end {
                let state = self.state();
                panic!("timed out: {what}\n{state:#}");
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    /// Pumps until the window is idle: nothing in flight and the page uncovered.
    pub fn settle(&mut self) {
        self.until(10.0, "idle", |v, _| {
            let r = v.engine().compositor().last_report().cloned().unwrap_or_default();
            (!v.engine().busy() && !r.covered).then_some(())
        });
    }

    pub fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.pump();
    }

    /// Keys with no engine refresh after them: only what GPUI itself does (dispatch, render).
    pub fn keys_no_refresh(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.cx.run_until_parked();
    }

    pub fn click_no_refresh(&mut self, selector: &'static str) {
        let bounds = self.cx.debug_bounds(selector).unwrap_or_else(|| panic!("no element {selector}"));
        self.cx.simulate_click(bounds.center(), Modifiers::none());
        self.cx.run_until_parked();
    }

    pub fn state(&mut self) -> Value {
        let view = self.view.clone();
        self.cx.update(|window, cx| view.read(cx).state(window, cx))
    }

    pub fn tab_ids(&mut self) -> Vec<u64> {
        self.view.update(self.cx, |v, _| v.engine().tabs().iter().map(|t| t.id.0).collect())
    }

    pub fn tree(&mut self) -> Value {
        self.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().expect("a11y tree")).unwrap())
    }

    /// (transaction, first pixel) of the page image the window last drew.
    pub fn drawn(&mut self) -> (Option<u64>, Option<u32>) {
        self.view.update(self.cx, |v, _| {
            let Content::Image(shared) = v.engine().content() else { return (None, None) };
            let latest = shared.latest.lock().unwrap();
            let pixel = latest.as_ref().and_then(|(_, i)| i.pixels.get(i.pixels.len() / 2).copied());
            (v.drawn_txn(), pixel)
        })
    }

    /// A line on the host's control channel, as the engine would write it (the fake host's
    /// `raw` test command): what a page can cause without the user.
    pub fn host_says(&mut self, tab: u64, line: Value) {
        self.view.update(self.cx, |v, _| {
            v.engine_mut()
                .browser_mut()
                .shell_mut()
                .test_command(TabId(tab), native_engine::Command::Test(json!({"raw": line.to_string()})));
        });
    }

    /// (target, host generation) of `tab`.
    pub fn binding(&mut self, tab: u64) -> (u64, u64) {
        self.view.update(self.cx, |v, _| {
            let t = v.engine().browser().shell().tab(TabId(tab)).expect("tab");
            (t.binding.expect("bound").target, t.nav.host_generation())
        })
    }
}

pub fn nodes_with_role<'v>(tree: &'v Value, role: &str) -> Vec<&'v Value> {
    tree["nodes"].as_object().unwrap().values().filter(|n| n["aria"]["role"] == role).collect()
}

pub fn report(what: &str, v: Value) {
    eprintln!("REVIEW {}", json!({"probe": what, "observed": v}));
}
