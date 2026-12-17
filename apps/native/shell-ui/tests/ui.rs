//! The window on GPUI's test platform (no display): the real browser model, compositor and
//! a real engine host process (native-engine's fake host, frames over shared memory), the
//! real key dispatch and focus, and the AccessKit tree GPUI would hand to VoiceOver/AT-SPI.
//!
//!   cargo build -p native-engine --bin axio-fake-host
//!   cargo test --features test-support --test ui
//!
//! `AXIO_FAKE_HOST` overrides where the fake host is (default: next to the test's target dir).
//! Each test prints `UI {json}` lines with what it checked.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use axio_shell_ui::content::Content;
use axio_shell_ui::engine::{Engine, EngineConfig, Host};
use axio_shell_ui::model::{Owner, layout};
use axio_shell_ui::ui::{self, Options, ShellView};
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use serde_json::{Value, json};

const CMD: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

fn fake_host() -> PathBuf {
    if let Ok(p) = std::env::var("AXIO_FAKE_HOST") {
        return p.into();
    }
    // target/<profile>/deps/ui-xxxx -> target/<profile>/axio-fake-host
    let exe = std::env::current_exe().unwrap();
    let p = exe.parent().unwrap().parent().unwrap().join("axio-fake-host");
    assert!(p.exists(), "{} missing: cargo build -p native-engine --bin axio-fake-host", p.display());
    p
}

const PAGES: [&str; 4] = ["https://alice.test/", "https://bob.test/", "https://carol.test/", "https://dave.test/"];

fn work(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("axio-shell-ui-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

struct Fx<'a> {
    view: Entity<ShellView>,
    cx: &'a mut VisualTestContext,
}

fn setup<'a>(cx: &'a mut TestAppContext, name: &str) -> Fx<'a> {
    setup_with(cx, name, Vec::new())
}

fn setup_with<'a>(cx: &'a mut TestAppContext, name: &str, extra: Vec<Host>) -> Fx<'a> {
    setup_search(cx, name, extra, "http://search.localhost:1/?q={query}")
}

fn setup_search<'a>(cx: &'a mut TestAppContext, name: &str, extra: Vec<Host>, template: &str) -> Fx<'a> {
    cx.update(ui::bind_keys);
    let config = EngineConfig {
        host: Host::Fake { binary: fake_host() },
        work: work(name),
        content: layout::content_size(),
        scale_120: 120,
        pages: PAGES.iter().map(|s| s.to_string()).collect(),
        search_template: template.into(),
        loopback_port: None,
        soft: true,
        extra,
    };
    let engine = Engine::start(&config).expect("engine");
    let (view, cx) = cx.add_window_view(|window, cx| ShellView::new(engine, Options::default(), window, cx));
    let mut fx = Fx { view, cx };
    // The first tab commits and shows a frame; the others commit hidden.
    fx.until(10.0, "first tab shown uncovered", |v, _| {
        let tabs = v.engine().tabs();
        let committed = v.engine().address().is_some_and(|a| a.text == PAGES[0]);
        (committed && tabs.len() == 4 && !tabs[0].covered).then_some(())
    });
    fx
}

impl Fx<'_> {
    fn pump(&mut self) {
        self.view.update(self.cx, |v, cx| {
            v.pump(cx);
        });
        self.cx.run_until_parked();
        // The test platform draws dirty windows inside run_until_parked but never delivers
        // a frame request, so `on_next_frame` never fires: mark the image the view drew as
        // painted here (what the frame callback does in the real window).
        self.view.update(self.cx, |v, _| {
            if let (Content::Image(shared), Some(txn)) = (v.engine().content(), v.drawn_txn()) {
                shared.painted.fetch_max(txn, std::sync::atomic::Ordering::AcqRel);
            }
        });
    }

    /// A frame now (what the real window's animation frames do).
    fn redraw(&mut self) {
        self.cx.update(|window, _| window.refresh());
        self.pump();
    }

    /// `until`, drawing a frame each time (for what a settled animation changes).
    fn until_drawn<T>(&mut self, secs: f64, what: &str, mut f: impl FnMut(&ShellView, &gpui::App) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        loop {
            self.redraw();
            if let Some(v) = self.view.update(self.cx, |v, cx| f(v, cx)) {
                return v;
            }
            if Instant::now() > end {
                let state = self.state();
                panic!("timed out: {what}\n{state:#}");
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    fn until<T>(&mut self, secs: f64, what: &str, mut f: impl FnMut(&ShellView, &gpui::App) -> Option<T>) -> T {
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

    fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.pump();
    }

    fn state(&mut self) -> Value {
        let view = self.view.clone();
        self.cx.update(|window, cx| view.read(cx).state(window, cx))
    }

    fn focus(&mut self) -> String {
        self.state()["focus"].as_str().unwrap().to_owned()
    }

    fn page_keys(&mut self) -> usize {
        self.state()["page_keys"].as_array().unwrap().len()
    }

    fn tab_ids(&mut self) -> Vec<u64> {
        self.view.update(self.cx, |v, _| v.engine().tabs().iter().map(|t| t.id.0).collect())
    }

    fn focus_tab(&mut self, id: u64) {
        // F6 into the tab list (the selected tab), then Down to the wanted one.
        self.keys("f6");
        if self.focus() == "address" {
            self.keys("f6");
        }
        for _ in 0..8 {
            if self.focus() == format!("tab:{id}") {
                return;
            }
            self.keys("down");
        }
        panic!("Down never reached tab:{id}: {:#}", self.state());
    }

    fn click(&mut self, selector: &'static str) {
        let bounds = self.cx.debug_bounds(selector).unwrap_or_else(|| panic!("no element {selector}"));
        self.cx.simulate_click(bounds.center(), Modifiers::none());
        self.pump();
    }
}

fn report(what: &str, v: Value) {
    eprintln!("UI {}", json!({"test": what, "result": v}));
}

#[gpui::test]
fn page_keys_stay_in_the_page_and_ui_keys_never_reach_it(cx: &mut TestAppContext) {
    let mut f = setup(cx, "keys");
    assert_eq!(f.focus(), "page");
    f.keys("a b c");
    assert_eq!(f.page_keys(), 3, "{:#}", f.state());
    // The page path goes through the compositor's routing (the fake host's tab accepts it).
    let inputs = f.state()["page_inputs"].clone();
    assert!(inputs.as_array().unwrap().iter().all(|i| i.as_str().unwrap().contains("Page")), "{inputs:#}");

    f.keys(&format!("{CMD}-l"));
    assert_eq!(f.focus(), "address");
    assert!(f.state()["menu_open"].as_bool().unwrap());
    f.keys("x y z down");
    let s = f.state();
    assert_eq!(s["address"], "xyz");
    assert_eq!(s["menu_cursor"], 0, "{s:#}");
    // Up from the first row goes back to the typed text, Down returns to it.
    f.keys("up");
    assert!(f.state()["menu_cursor"].is_null());
    f.keys("down");
    assert_eq!(f.state()["menu_cursor"], 0);
    f.keys("escape");
    let s = f.state();
    assert!(!s["menu_open"].as_bool().unwrap());
    assert_eq!(s["focus"], "page");
    assert_eq!(s["address"], PAGES[0], "Escape reverts the edit to the committed address");
    // Not one of the UI's keys reached the page.
    assert_eq!(f.page_keys(), 3, "{s:#}");
    // And the page's own keys did not move the UI: no menu, no focus change.
    f.keys("d e");
    let s = f.state();
    assert_eq!((s["focus"].as_str(), s["menu_open"].as_bool(), f.page_keys()), (Some("page"), Some(false), 5));
    report("keys", json!({"page_keys": f.page_keys(), "focus_returns": s["focus_returns"]}));
}

#[gpui::test]
fn escape_gives_focus_back_to_the_control_that_had_it(cx: &mut TestAppContext) {
    let mut f = setup(cx, "return");
    let ids = f.tab_ids();
    let mut cases = Vec::new();
    // 1. From the page.
    f.keys(&format!("{CMD}-l escape"));
    cases.push(("page", f.focus()));
    // 2. From the third sidebar tab (not the selected one).
    f.focus_tab(ids[2]);
    f.keys(&format!("{CMD}-l"));
    assert_eq!(f.focus(), "address");
    f.keys("q escape");
    cases.push(("tab", f.focus()));
    assert_eq!(f.focus(), format!("tab:{}", ids[2]));
    // 3. From the sidebar button (after the tabs, New tab and Settings).
    for _ in 0..8 {
        if f.focus() == "sidebar-button" {
            break;
        }
        f.keys("tab");
    }
    assert_eq!(f.focus(), "sidebar-button", "Tab from a tab reaches the sidebar button: {:#}", f.state());
    f.keys(&format!("{CMD}-l escape"));
    cases.push(("sidebar-button", f.focus()));
    // 4. F6 into the address bar from the page and back with Escape.
    let page = f.view.update(f.cx, |v, cx| v.page_handle(cx));
    f.cx.update(|window, cx| window.focus(&page, cx));
    f.keys("f6");
    assert_eq!(f.focus(), "address");
    f.keys("escape");
    cases.push(("page via f6", f.focus()));
    let s = f.state();
    report("focus_return", json!({"cases": cases, "log": s["focus_returns"]}));
    assert_eq!(cases[0].1, "page");
    assert_eq!(cases[2].1, "sidebar-button");
    assert_eq!(cases[3].1, "page");
    let returns = s["focus_returns"].as_array().unwrap();
    assert!(returns.iter().all(|r| r[1] == r[2]), "every return landed where expected: {returns:#?}");
    assert_eq!(f.page_keys(), 0, "no UI key reached the page");
}

#[gpui::test]
fn choosing_navigates_through_the_omnibox_and_focuses_the_page(cx: &mut TestAppContext) {
    let mut f = setup(cx, "choose");
    // Keyboard: type an address, Down to the first suggestion, Enter.
    f.keys(&format!("{CMD}-l"));
    f.keys("e r i n . t e s t down enter");
    let s = f.state();
    assert!(!s["menu_open"].as_bool().unwrap(), "{s:#}");
    assert_eq!(s["focus"], "page");
    // (I3, the bar keeping the old address until the new document commits, is
    // tests/engine.rs's slow-frame test: the fake host here commits at once.)
    f.until(10.0, "erin.test committed", |v, _| v.engine().address().filter(|a| a.text == "https://erin.test/").map(|_| ()));

    // Mouse: open the menu, click the row that switches to an open tab (above the page).
    f.keys(&format!("{CMD}-l"));
    f.keys("c a r o l");
    let rows = f.view.update(f.cx, |v, _| v.suggestions().to_vec());
    let row = rows.iter().position(|s| matches!(s.kind, native_shell::omnibox::SuggestionKind::OpenTab(_))).expect("open-tab row");
    let selector: &'static str = Box::leak(format!("suggestion-{row}").into_boxed_str());
    f.click(selector);
    let s = f.state();
    assert!(!s["menu_open"].as_bool().unwrap(), "{s:#}");
    assert_eq!(s["focus"], "page");
    let selected: Vec<_> = s["tabs"].as_array().unwrap().iter().filter(|t| t["selected"] == true).cloned().collect();
    assert_eq!(selected.len(), 1);
    f.until(5.0, "carol shown", |v, _| v.engine().address().filter(|a| a.text == PAGES[2]).map(|_| ()));

    // Refused text (a local path) loads nothing and keeps the menu and the text.
    f.keys(&format!("{CMD}-l"));
    f.keys("f i l e : / / / e t c / h o s t s enter");
    let s = f.state();
    assert!(s["menu_open"].as_bool().unwrap(), "{s:#}");
    assert_eq!(s["focus"], "address");
    assert!(s["ui"].as_array().unwrap().iter().any(|u| u.as_str().unwrap().starts_with("refused")), "{s:#}");
    f.keys("escape");
    assert_eq!(f.focus(), "page");
    report("choose", json!({"ui": f.state()["ui"]}));
    assert_eq!(f.page_keys(), 0);
}

#[gpui::test]
fn keyboard_focus_does_not_select_until_activated(cx: &mut TestAppContext) {
    let mut f = setup(cx, "tab-activation");
    let ids = f.tab_ids();
    f.focus_tab(ids[0]);
    f.keys("tab");
    assert_eq!(f.focus(), format!("tab:{}", ids[1]));
    assert_eq!(selected_id(&f.state()), ids[0]);
    f.keys("enter");
    assert_eq!(selected_id(&f.state()), ids[1]);
    f.keys("shift-tab");
    assert_eq!(f.focus(), format!("tab:{}", ids[0]));
    assert_eq!(selected_id(&f.state()), ids[1]);
    f.keys("space");
    assert_eq!(selected_id(&f.state()), ids[0]);
}

#[gpui::test]
fn tab_and_f6_move_through_the_chrome_and_into_the_page(cx: &mut TestAppContext) {
    let mut f = setup(cx, "tabbing");
    let ids = f.tab_ids();
    f.focus_tab(ids[0]);
    let mut order = vec![f.focus()];
    for _ in 0..(ids.len() + 3) {
        f.keys("tab");
        order.push(f.focus());
    }
    let mut expected: Vec<String> = ids.iter().map(|id| format!("tab:{id}")).collect();
    expected.extend(["new-tab-button", "settings-button", "sidebar-button", "page"].map(String::from));
    report("tab_order", json!({"order": order, "expected": expected}));
    assert_eq!(order, expected);
    // Tab inside the page is the page's (a web page moves through its own fields).
    f.keys("tab");
    assert_eq!(f.focus(), "page");
    assert_eq!(f.page_keys(), 1);
    // Shift-Tab out of the chrome backwards, and F6 out of the page.
    f.keys("f6");
    assert_eq!(f.focus(), "address");
    f.keys("f6");
    assert!(f.focus().starts_with("tab:"));
    f.keys("f6");
    assert_eq!(f.focus(), "page");
    f.keys("shift-f6");
    assert!(f.focus().starts_with("tab:"));
    // Enter on a focused tab selects it.
    f.keys("down down enter");
    let focused = f.focus();
    let s = f.state();
    let selected = s["tabs"].as_array().unwrap().iter().find(|t| t["selected"] == true).unwrap()["id"].as_u64().unwrap();
    assert_eq!(focused, format!("tab:{selected}"));
    // In the floating bar Tab and Shift-Tab move through the suggestions; Escape leaves it.
    f.keys(&format!("{CMD}-l"));
    f.keys("c a r tab");
    let s = f.state();
    assert_eq!((s["focus"].as_str(), s["menu_cursor"].as_u64()), (Some("address"), Some(0)), "{s:#}");
    f.keys("shift-tab");
    assert!(f.state()["menu_cursor"].is_null());
    f.keys("escape");
    assert_eq!(f.focus(), focused);
    assert_eq!(f.page_keys(), 1);
}

fn test_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("axio-shell-ui-test-{}-{name}", std::process::id()))
}

/// Cmd-B hides the sidebar: the page gets the whole window (the engine's size follows when
/// the animation settles), the choice is kept, and the sidebar comes back over the page
/// (the left edge, F6) without resizing it. Escape closes the overlay; Cmd-B brings it back.
#[gpui::test]
fn cmd_b_hides_the_sidebar_and_it_comes_back_over_the_page(cx: &mut TestAppContext) {
    let mut f = setup(cx, "sidebar");
    let shown = f.view.update(f.cx, |v, _| v.engine().content_size());
    f.keys(&format!("{CMD}-b"));
    assert!(!f.view.update(f.cx, |v, _| v.expanded()));
    assert!(axio_shell_ui::prefs::Prefs::load(&test_dir("sidebar")).sidebar_hidden, "kept");
    let full = f.until_drawn(5.0, "page fills the window", |v, _| {
        let s = v.engine().content_size();
        (s.0 > shown.0 && s.1 > shown.1).then_some(s)
    });
    // F6 from the page: the address bar, then the tabs, over the page.
    f.keys("f6");
    assert_eq!(f.focus(), "address");
    f.keys("f6");
    let s = f.state();
    assert!(s["focus"].as_str().unwrap().starts_with("tab:"), "{s:#}");
    assert_eq!(s["peek"], 1.0, "the overlay is in: {s:#}");
    assert_eq!(f.view.update(f.cx, |v, _| v.engine().content_size()), full, "the overlay does not resize the page");
    // Escape: the overlay goes and the page has focus.
    f.keys("escape");
    let s = f.state();
    assert_eq!((s["focus"].as_str(), s["peek"].as_f64()), (Some("page"), Some(0.0)), "{s:#}");
    // The pointer at the left edge brings it in too, and moves no focus.
    let mut edge = None;
    for _ in 0..50 {
        edge = f.cx.debug_bounds("sidebar-edge");
        if edge.is_some() {
            break;
        }
        // The test platform never delivers the animation's frame requests: draw again.
        f.redraw();
        std::thread::sleep(Duration::from_millis(10));
    }
    let edge = edge.unwrap_or_else(|| panic!("the edge strip: {:#}", f.state()));
    f.cx.simulate_mouse_move(edge.center(), None, Modifiers::none());
    f.pump();
    let s = f.state();
    assert_eq!(s["peek"], 1.0, "{s:#}");
    assert_eq!(s["focus"], "page", "the pointer moves no focus");
    // Cmd-B again: shown, kept, the page back to its size beside it.
    f.keys(&format!("{CMD}-b"));
    assert!(f.view.update(f.cx, |v, _| v.expanded()));
    assert!(!axio_shell_ui::prefs::Prefs::load(&test_dir("sidebar")).sidebar_hidden);
    f.until_drawn(5.0, "page beside the sidebar", |v, _| (v.engine().content_size() == shown).then_some(()));
    report("sidebar", json!({"shown": shown, "full": full, "ui": f.state()["ui"]}));
    assert_eq!(f.page_keys(), 0);
}

/// Settings is a modal dialog: Cmd-, opens it with focus in it, Tab moves
/// through its options, Enter applies one (kept in the prefs), Escape / Cmd-W / Done close it
/// and the page comes back focused. Reduce motion makes the sidebar move without animation.
#[gpui::test]
fn settings_opens_applies_and_closes_from_the_keyboard(cx: &mut TestAppContext) {
    let mut f = setup(cx, "settings");
    let ids = f.tab_ids();
    f.keys(&format!("{CMD}-,"));
    let s = f.state();
    assert_eq!((s["settings_open"].as_bool(), s["focus"].as_str()), (Some(true), Some("settings")), "{s:#}");
    f.keys("tab tab enter");
    assert_eq!(f.state()["settings_section"], "Appearance");
    f.keys("tab tab");
    assert_eq!(f.focus(), "option:appearance:system");
    f.keys("tab tab enter");
    assert_eq!(f.focus(), "option:appearance:dark");
    assert_eq!(axio_shell_ui::prefs::Prefs::load(&test_dir("settings")).appearance, axio_shell_ui::prefs::Appearance::Dark);
    f.keys("shift-tab");
    assert_eq!(f.focus(), "option:appearance:light");
    // Escape closes it.
    f.keys("escape");
    let s = f.state();
    assert_eq!((s["settings_open"].as_bool(), s["focus"].as_str()), (Some(false), Some("page")), "{s:#}");
    // Cmd-W closes Settings, not the tab under it.
    f.keys(&format!("{CMD}-, {CMD}-w"));
    let s = f.state();
    assert_eq!((s["settings_open"].as_bool(), f.tab_ids()), (Some(false), ids.clone()), "{s:#}");
    // The Settings button and Done.
    f.click("settings-button");
    assert!(f.state()["settings_open"].as_bool().unwrap());
    let view = f.view.clone();
    f.cx.update(|window, cx| view.update(cx, |v, cx| v.apply_option("motion:reduce", window, cx)));
    f.cx.update(|window, cx| view.update(cx, |v, cx| v.apply_option("done", window, cx)));
    f.pump();
    let s = f.state();
    assert_eq!((s["settings_open"].as_bool(), s["focus"].as_str()), (Some(false), Some("page")), "{s:#}");
    assert_eq!(axio_shell_ui::prefs::Prefs::load(&test_dir("settings")).motion, axio_shell_ui::prefs::Motion::Reduce);
    // Reduce motion: Cmd-B lands at once.
    f.keys(&format!("{CMD}-b"));
    std::thread::sleep(Duration::from_millis(5));
    let s = f.state();
    assert_eq!(s["sidebar_now"], 0.0, "no animation: {s:#}");
    report("settings", json!({"ui": s["ui"]}));
    assert_eq!(f.page_keys(), 0);
}

#[gpui::test]
fn tabs_are_tabs_with_names_and_a_click_action_for_assistive_tech(cx: &mut TestAppContext) {
    let mut f = setup(cx, "a11y");
    f.cx.simulate_accessibility_activation();
    f.pump();
    let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().expect("a11y tree")).unwrap());
    let nodes = tree["nodes"].as_object().unwrap();
    let with_role = |role: &str| -> Vec<&Value> { nodes.values().filter(|n| n["aria"]["role"] == role).collect() };
    let tabs = with_role("Tab");
    let lists = with_role("TabList");
    report(
        "a11y",
        json!({"tabs": tabs.iter().map(|t| &t["aria"]).collect::<Vec<_>>(), "tablists": lists.iter().map(|t| &t["aria"]).collect::<Vec<_>>(),
               "combobox": with_role("ComboBox").iter().map(|t| &t["aria"]).collect::<Vec<_>>()}),
    );
    assert_eq!(tabs.len(), 4, "{tree:#}");
    assert!(lists.iter().any(|l| l["aria"]["label"] == "Tabs"));
    for t in &tabs {
        assert!(!t["aria"]["label"].as_str().unwrap_or("").is_empty(), "named: {t:#}");
        let actions: Vec<&str> = t["aria"]["on_action"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        assert!(actions.contains(&"Click"), "AXPress / AT-SPI click: {actions:?}");
    }
    assert_eq!(tabs.iter().filter(|t| t["aria"]["selected"] == true).count(), 1);
    assert_eq!(with_role("ComboBox").len(), 0, "the address field is the floating bar's, closed at rest");
    assert!(
        with_role("Button").iter().any(|b| b["aria"]["label"].as_str().unwrap_or("").starts_with("Address and search")),
        "the sidebar's address pill: {tree:#}"
    );
    // A click on another tab (what GPUI's own Click fallback does at the node's bounds)
    // selects it and the tree follows.
    let ids = f.tab_ids();
    let selector: &'static str = Box::leak(format!("tab-{}", ids[3]).into_boxed_str());
    f.click(selector);
    f.pump();
    let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap());
    let selected: Vec<String> = tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .filter(|n| n["aria"]["role"] == "Tab" && n["aria"]["selected"] == true)
        .map(|n| n["aria"]["label"].as_str().unwrap().to_owned())
        .collect();
    let want = f.view.update(f.cx, |v, _| v.engine().tabs().into_iter().find(|t| t.selected).unwrap());
    assert_eq!(want.id.0, ids[3]);
    assert_eq!(selected, vec![want.name]);
    f.keys(&format!("{CMD}-l"));
    let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap());
    let combos = tree["nodes"].as_object().unwrap().values().filter(|n| n["aria"]["role"] == "ComboBox").count();
    assert_eq!(combos, 1, "the open bar's address field");
    let _ = Owner::Page;
}


/// Fix round 1 (review finding 6): a refused address is announced. The refusal row is an
/// alert, it becomes the screen reader's focus (the field's active descendant) the moment
/// Enter is refused, and the field's description says the same; nothing loads.
#[gpui::test]
fn a_refusal_is_the_screen_readers_focus_and_the_fields_description(cx: &mut TestAppContext) {
    let mut f = setup(cx, "refusal_a11y");
    f.until(10.0, "first page", |v, _| v.engine().address().filter(|a| !a.text.is_empty()).map(|_| ()));
    f.cx.simulate_accessibility_activation();
    f.keys(&format!("{CMD}-l"));
    f.cx.simulate_input("https://alice:hunter2@bank.test/");
    f.keys("enter");
    f.pump();
    let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap());
    let active = tree["active_descendant_focus"].as_str().map(|k| tree["nodes"][k]["aria"].clone()).unwrap_or_default();
    let combo: Vec<Value> = tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .filter(|n| n["aria"]["role"] == "ComboBox")
        .map(|n| n["aria"].clone())
        .collect();
    let s = f.state();
    report("refusal_a11y", json!({"active_descendant": active, "combobox": combo, "ui_last": s["ui"].as_array().unwrap().last()}));
    assert!(s["ui"].as_array().unwrap().last().unwrap().as_str().unwrap().starts_with("refused Credentials"));
    assert_eq!(active["role"], "Alert", "the refusal is the focus: {active:#}");
    assert!(active["label"].as_str().unwrap_or("").contains("user name and password"), "{active:#}");
    assert!(combo[0]["description"].as_str().unwrap_or("").contains("user name and password"), "{combo:?}");
    assert_eq!(s["address_view"]["pending"], Value::Null, "nothing loads");
}

fn press_release(f: &mut Fx, keys: &str) {
    for k in keys.split(' ') {
        f.cx.simulate_keystrokes(k);
        let keystroke = gpui::Keystroke::parse(leak(k.to_owned())).unwrap();
        f.cx.simulate_event(gpui::KeyUpEvent { keystroke });
        f.pump();
    }
}

fn selected_id(s: &Value) -> u64 {
    s["tabs"].as_array().unwrap().iter().find(|t| t["selected"] == true).unwrap()["id"].as_u64().unwrap()
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Cmd/Ctrl-T, -W, -R and Ctrl-Shift-PageUp/PageDown are the browser's even while the page
/// has focus: none reaches the page, and each does what it says.
#[gpui::test]
fn new_close_reload_and_move_keys_are_the_browsers_not_the_pages(cx: &mut TestAppContext) {
    let mut f = setup(cx, "tab_keys");
    let ids = f.tab_ids();
    assert_eq!(f.focus(), "page");
    // New tab: the floating bar, focused, empty, its menu open; no tab until a choice.
    f.keys(&format!("{CMD}-t"));
    let s = f.state();
    assert_eq!(f.tab_ids(), ids, "{s:#}");
    assert_eq!((s["focus"].as_str(), s["address"].as_str(), s["menu_open"].as_bool()), (Some("address"), Some(""), Some(true)), "{s:#}");
    assert_eq!(s["new_tab_mode"], true);
    // Escape leaves no empty tab: the page that had focus has it again.
    f.keys("escape");
    let s = f.state();
    assert_eq!((f.tab_ids(), s["focus"].as_str(), s["new_tab_mode"].as_bool()), (ids.clone(), Some("page"), Some(false)), "{s:#}");
    assert_eq!(s["address"], PAGES[0]);
    // A choice opens the tab, on screen, with the page focused.
    f.keys(&format!("{CMD}-t"));
    f.keys("e r i n . t e s t down enter");
    let s = f.state();
    let tabs = f.tab_ids();
    assert_eq!(tabs.len(), 5, "{s:#}");
    let new = *tabs.last().unwrap();
    assert_eq!((selected_id(&s), s["focus"].as_str()), (new, Some("page")), "{s:#}");
    f.until(10.0, "erin committed", |v, _| v.engine().address().filter(|a| a.text == "https://erin.test/").map(|_| ()));
    // A blank commit racing the destination would swallow WebKit load failures.
    f.view.read_with(f.cx, |v, _| {
        let browser = v.engine().browser();
        assert_eq!(browser.tab(browser.visible().unwrap()).unwrap().nav.generation(), 1);
    });
    // Close: the tab selected before it (alice) is back on screen, focus stays in the page.
    f.keys(&format!("{CMD}-w"));
    let s = f.state();
    assert_eq!(f.tab_ids(), ids, "{s:#}");
    assert_eq!(selected_id(&s), ids[0]);
    assert_eq!(s["focus"], "page");
    f.until(10.0, "alice shown", |v, _| v.engine().address().filter(|a| a.text == PAGES[0]).map(|_| ()));
    // Reload.
    f.keys(&format!("{CMD}-r"));
    let ui: Vec<String> = f.state()["ui"].as_array().unwrap().iter().map(|u| u.as_str().unwrap().to_owned()).collect();
    assert!(ui.contains(&"reload".to_owned()) && !ui.iter().any(|u| u.starts_with("reload_failed")), "{ui:?}");
    // Move the selected tab down twice and back up once; up at the top does nothing.
    f.keys("ctrl-shift-pagedown ctrl-shift-pagedown");
    assert_eq!(f.tab_ids(), vec![ids[1], ids[2], ids[0], ids[3]]);
    f.keys("ctrl-shift-pageup");
    assert_eq!(f.tab_ids(), vec![ids[1], ids[0], ids[2], ids[3]]);
    f.keys("ctrl-shift-pageup ctrl-shift-pageup");
    assert_eq!(f.tab_ids(), vec![ids[0], ids[1], ids[2], ids[3]]);
    let s = f.state();
    assert_eq!((selected_id(&s), s["focus"].as_str()), (ids[0], Some("page")));
    report("tab_keys", json!({"ui": s["ui"], "page_keys": s["page_keys"]}));
    assert_eq!(f.page_keys(), 0, "no browser key reached the page: {s:#}");
}

/// Back and Forward (Cmd-[ / Cmd-], Alt-Left / Alt-Right elsewhere) are the browser's even
/// while the page has focus, and the toolbar's Back, Forward and Reload buttons do the same
/// without taking focus from the page.
#[gpui::test]
fn back_forward_keys_and_toolbar_buttons_are_the_browsers(cx: &mut TestAppContext) {
    let mut f = setup(cx, "history_keys");
    assert_eq!(f.focus(), "page");
    let (back, forward) = if cfg!(target_os = "macos") { ("cmd-[", "cmd-]") } else { ("alt-left", "alt-right") };
    f.keys(&format!("{back} {forward}"));
    f.click("nav-back");
    f.click("nav-forward");
    f.click("nav-reload");
    let s = f.state();
    let ui: Vec<String> = s["ui"].as_array().unwrap().iter().map(|u| u.as_str().unwrap().to_owned()).collect();
    let history: Vec<&str> = ui.iter().map(String::as_str).filter(|u| ["back", "forward", "reload"].contains(u)).collect();
    assert_eq!(history, ["back", "forward", "back", "forward", "reload"], "{ui:?}");
    assert!(!ui.iter().any(|u| u.starts_with("history_failed") || u.starts_with("reload_failed")), "{ui:?}");
    assert_eq!(s["focus"], "page", "a toolbar button takes no focus: {s:#}");
    report("history_keys", json!({"ui": s["ui"], "page_keys": s["page_keys"]}));
    assert_eq!(f.page_keys(), 0, "no browser key reached the page: {s:#}");
}

/// Closing every tab leaves one new, empty tab with its address field focused (the window
/// stays). Delete on a focused row closes that row and focus moves to the row on screen.
#[gpui::test]
fn closing_tabs_keeps_focus_somewhere_sensible_and_the_last_close_leaves_a_new_tab(cx: &mut TestAppContext) {
    let mut f = setup(cx, "last_tab");
    let ids = f.tab_ids();
    // A row that is not on screen: Delete closes it, focus goes to the selected tab's row.
    f.focus_tab(ids[2]);
    f.keys("delete");
    let s = f.state();
    assert_eq!(f.tab_ids(), vec![ids[0], ids[1], ids[3]], "{s:#}");
    assert_eq!((selected_id(&s), s["focus"].as_str().unwrap()), (ids[0], format!("tab:{}", ids[0]).as_str()));
    // The selected row itself: Backspace closes it; focus follows to the next tab on screen.
    f.keys("backspace");
    let s = f.state();
    let now = selected_id(&s);
    assert_eq!(f.tab_ids().len(), 2);
    assert_eq!(s["focus"].as_str().unwrap(), format!("tab:{now}"), "{s:#}");
    // Into the page, then Cmd-W until one tab is left, then once more.
    let page = f.view.update(f.cx, |v, cx| v.page_handle(cx));
    f.cx.update(|window, cx| window.focus(&page, cx));
    f.keys(&format!("{CMD}-w"));
    assert_eq!(f.tab_ids().len(), 1);
    assert_eq!(f.focus(), "page");
    let last = f.tab_ids()[0];
    f.keys(&format!("{CMD}-w"));
    let s = f.state();
    let tabs = f.tab_ids();
    assert_eq!(tabs.len(), 1, "{s:#}");
    assert_ne!(tabs[0], last, "a new tab took the last one's place");
    assert_eq!((s["focus"].as_str(), s["address"].as_str()), (Some("address"), Some("")), "{s:#}");
    report("last_tab", json!({"ui": s["ui"]}));
    assert_eq!(f.page_keys(), 0);
}

/// The mouse: a row's close button closes that row without selecting it or moving focus, a
/// middle click closes a row, the New tab button opens one, a drag puts a row elsewhere.
#[gpui::test]
fn close_buttons_middle_click_new_tab_button_and_drag_reorder(cx: &mut TestAppContext) {
    let mut f = setup(cx, "tab_mouse");
    let ids = f.tab_ids();
    // A hidden row's close button (shown on hover): selection and focus stay.
    let sel = leak(format!("tab-{}", ids[2]));
    let b = f.cx.debug_bounds(sel).unwrap();
    f.cx.simulate_mouse_move(b.center(), None, Modifiers::none());
    f.click(leak(format!("tab-close-{}", ids[2])));
    let s = f.state();
    assert_eq!(f.tab_ids(), vec![ids[0], ids[1], ids[3]], "{s:#}");
    assert_eq!((selected_id(&s), s["focus"].as_str()), (ids[0], Some("page")), "{s:#}");
    // Middle click on a row: closed, focus stays in the page.
    let b = f.cx.debug_bounds(leak(format!("tab-{}", ids[1]))).unwrap();
    f.cx.simulate_mouse_down(b.center(), gpui::MouseButton::Middle, Modifiers::none());
    f.cx.simulate_mouse_up(b.center(), gpui::MouseButton::Middle, Modifiers::none());
    f.pump();
    let s = f.state();
    assert_eq!(f.tab_ids(), vec![ids[0], ids[3]], "{s:#}");
    assert_eq!((selected_id(&s), s["focus"].as_str()), (ids[0], Some("page")), "{s:#}");
    // The New tab button: the floating bar, and the tab once something is chosen.
    f.click("new-tab");
    let s = f.state();
    assert_eq!(f.tab_ids().len(), 2, "{s:#}");
    assert_eq!((s["focus"].as_str(), s["address"].as_str(), s["new_tab_mode"].as_bool()), (Some("address"), Some(""), Some(true)), "{s:#}");
    f.keys("e r i n . t e s t down enter");
    let s = f.state();
    let tabs = f.tab_ids();
    assert_eq!(tabs.len(), 3, "{s:#}");
    let new = tabs[2];
    assert_eq!((selected_id(&s), s["focus"].as_str()), (new, Some("page")), "{s:#}");
    // Drag the first row onto the last: it goes to the last place, nothing is selected by it.
    let from = f.cx.debug_bounds(leak(format!("tab-{}", ids[0]))).unwrap().center();
    let to = f.cx.debug_bounds(leak(format!("tab-{new}"))).unwrap().center();
    f.cx.simulate_mouse_down(from, gpui::MouseButton::Left, Modifiers::none());
    let steps = 6;
    for i in 1..=steps {
        let p = gpui::point(from.x + (to.x - from.x) * (i as f32 / steps as f32), from.y + (to.y - from.y) * (i as f32 / steps as f32));
        f.cx.simulate_mouse_move(p, gpui::MouseButton::Left, Modifiers::none());
    }
    f.cx.simulate_mouse_up(to, gpui::MouseButton::Left, Modifiers::none());
    f.pump();
    let s = f.state();
    assert_eq!(f.tab_ids(), vec![ids[3], new, ids[0]], "{s:#}");
    assert_eq!(selected_id(&s), new, "a drag selects nothing: the new tab stays on screen");
    report("tab_mouse", json!({"ui": s["ui"]}));
    assert_eq!(f.page_keys(), 0);
}

/// Enter on the focused New tab button opens exactly one tab.
#[gpui::test]
fn the_new_tab_button_is_a_named_button_in_the_tab_order(cx: &mut TestAppContext) {
    let mut f = setup(cx, "new_tab_button");
    let ids = f.tab_ids();
    f.focus_tab(*ids.last().unwrap());
    f.keys("tab");
    assert_eq!(f.focus(), "new-tab-button");
    f.keys("tab");
    assert_eq!(f.focus(), "settings-button");
    f.keys("tab");
    assert_eq!(f.focus(), "sidebar-button");
    f.keys("tab");
    assert_eq!(f.focus(), "page", "the page follows the sidebar's buttons");
    f.focus_tab(*ids.last().unwrap());
    f.keys("tab enter");
    let s = f.state();
    assert_eq!((f.tab_ids().len(), s["focus"].as_str(), s["new_tab_mode"].as_bool()), (4, Some("address"), Some(true)), "{s:#}");
    f.keys("e r i n . t e s t down enter");
    let s = f.state();
    assert_eq!(f.tab_ids().len(), 5, "one tab, not two: {s:#}");
    f.cx.simulate_accessibility_activation();
    f.pump();
    let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap());
    let buttons: Vec<&Value> = tree["nodes"].as_object().unwrap().values().filter(|n| n["aria"]["role"] == "Button").map(|n| &n["aria"]).collect();
    let labels: Vec<&str> = buttons.iter().map(|b| b["label"].as_str().unwrap_or("")).collect();
    let rows = f.view.update(f.cx, |v, _| v.engine().tabs());
    report("tab_buttons_a11y", json!({"buttons": labels}));
    assert!(labels.contains(&"New tab"), "{labels:?}");
    for r in &rows {
        let want = format!("Close {}", r.name);
        let b = buttons.iter().find(|b| b["label"] == want.as_str()).unwrap_or_else(|| panic!("no {want}: {labels:?}"));
        let actions: Vec<&str> = b["on_action"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        assert!(actions.contains(&"Click"), "{want}: {actions:?}");
    }
    assert_eq!(f.page_keys(), 0);
}

/// Review (Astra, 12 Dec): the New tab button is a focus owner like the others. Escape from
/// the address field gives focus back to it, and closing a tab (another row's close button,
/// a middle click, Cmd/Ctrl-W) leaves it there.
#[gpui::test]
fn focus_comes_back_to_the_new_tab_button(cx: &mut TestAppContext) {
    let mut f = setup(cx, "new_tab_focus");
    let ids = f.tab_ids();
    f.focus_tab(*ids.last().unwrap());
    f.keys("tab");
    assert_eq!(f.focus(), "new-tab-button");
    f.keys(&format!("{CMD}-l"));
    assert_eq!(f.focus(), "address");
    f.keys("q escape");
    let s = f.state();
    assert_eq!(s["focus"], "new-tab-button", "{s:#}");
    let returns = s["focus_returns"].as_array().unwrap();
    assert!(returns.iter().all(|r| r[1] == r[2]), "{returns:#?}");
    // A background row's close button.
    f.click(leak(format!("tab-close-{}", ids[2])));
    assert_eq!(f.tab_ids().len(), 3);
    assert_eq!(f.focus(), "new-tab-button");
    // A middle click on another background row.
    let b = f.cx.debug_bounds(leak(format!("tab-{}", ids[1]))).unwrap();
    f.cx.simulate_mouse_down(b.center(), gpui::MouseButton::Middle, Modifiers::none());
    f.cx.simulate_mouse_up(b.center(), gpui::MouseButton::Middle, Modifiers::none());
    f.pump();
    assert_eq!(f.tab_ids().len(), 2);
    assert_eq!(f.focus(), "new-tab-button");
    // Cmd/Ctrl-W closes the tab on screen; focus stays on the button.
    f.keys(&format!("{CMD}-w"));
    let s = f.state();
    assert_eq!(f.tab_ids(), vec![ids[3]], "{s:#}");
    assert_eq!(s["focus"], "new-tab-button", "{s:#}");
    report("new_tab_focus", json!({"ui": s["ui"], "focus_returns": s["focus_returns"]}));
    assert_eq!(f.page_keys(), 0);
}

/// Review (Astra, 12 Dec): the GPUI page element (the page on Linux) sends the editing keys
/// with their W3C codes and every release, each where its press went. (What a real engine
/// makes of them: `native-compositor/tests/webkit_linux.rs` `text_editing_with_the_shells_keys`
/// sends these same keys to WPE.) A release whose press the UI took (the W of Cmd/Ctrl-W)
/// never reaches the page.
#[gpui::test]
fn the_page_gets_editing_keys_with_their_codes_and_their_releases(cx: &mut TestAppContext) {
    let mut f = setup(cx, "editing_keys");
    assert_eq!(f.focus(), "page");
    f.view.update(f.cx, |v, _| v.engine_mut().page_inputs.clear());
    // A press and its release each, as a real window delivers them (`simulate_keystrokes`
    // sends presses only).
    press_release(&mut f, "a b c left backspace delete home end shift-left 1 .");
    let inputs: Vec<(String, String, u32)> =
        f.view.update(f.cx, |v, _| v.engine().page_inputs.iter().map(|p| (p.what.clone(), p.routed.clone(), p.code)).collect());
    report("editing_keys", json!(inputs.iter().map(|(w, r, c)| format!("{w} {c:#08x} {r}")).collect::<Vec<_>>()));
    let presses: Vec<u32> = inputs.iter().filter(|(w, ..)| !w.starts_with("key up")).map(|(_, _, c)| *c & 0xffff).collect();
    assert_eq!(presses, vec![0x04, 0x05, 0x06, 0x50, 0x2A, 0x4C, 0x4A, 0x4D, 0x50, 0x1E, 0x37], "{inputs:#?}");
    let ups = inputs.iter().filter(|(w, ..)| w.starts_with("key up")).count();
    assert_eq!(ups, presses.len(), "a release for every press: {inputs:#?}");
    assert!(inputs.iter().all(|(_, r, _)| r.starts_with("Page")), "every one reached the page: {inputs:#?}");
    // Text goes with presses only.
    let a = &inputs[0];
    assert_eq!(a.0, "key \"a\"");
    // Cmd/Ctrl-W: the UI's; its release reaches no page.
    f.view.update(f.cx, |v, _| v.engine_mut().page_inputs.clear());
    press_release(&mut f, &format!("{CMD}-w"));
    let after: Vec<(String, String)> = f.view.update(f.cx, |v, _| v.engine().page_inputs.iter().map(|p| (p.what.clone(), p.routed.clone())).collect());
    assert!(after.iter().all(|(w, r)| w.starts_with("key up") && !r.starts_with("Page")), "{after:?}");
    assert_eq!(f.tab_ids().len(), 3);
}

/// The Preview selection is an ordinary accessible settings action. Exercise it
/// on an empty tab so the test platform never has to start a real Gecko host.
#[cfg(all(target_os = "macos", feature = "preview-gecko"))]
#[gpui::test]
fn preview_gecko_is_selectable_and_only_changes_new_tabs(cx: &mut TestAppContext) {
    let extra = ["chromium", "gecko"].map(|engine| Host::FakeAs { engine, binary: fake_host() });
    let mut f = setup_with(cx, "gecko-choice", extra.into());
    let tabs = f.tab_ids();
    f.cx.simulate_accessibility_activation();
    f.keys(&format!("{CMD}-,"));
    let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap());
    for label in ["Gecko", "Reopen in Gecko", "Chromium", "Reopen in Chromium"] {
        assert!(tree["nodes"].as_object().unwrap().values().any(|node| {
            node["aria"]["role"] == "Button" && node["aria"]["label"] == label
        }), "missing accessible choice {label}");
    }
    f.click("option-engine:gecko");
    let s = f.state();
    assert_eq!(s["default_engine"], "gecko");
    assert_eq!(f.tab_ids(), tabs);
    assert!(s["tabs"].as_array().unwrap().iter().all(|tab| tab["engine"] == "fake"));
    let saved: Value = serde_json::from_slice(&std::fs::read(test_dir("gecko-choice").join("settings.json")).unwrap()).unwrap();
    assert_eq!(saved["version"], 2);
    assert_eq!(saved["default_engine"], "gecko");
    f.keys("escape");
    f.keys(&format!("{CMD}-t"));
    // Cmd-T opens the address chooser first. Cancelling never creates a tab.
    assert_eq!(f.state()["new_tab_mode"], true);
    f.keys("escape");
    assert_eq!(f.tab_ids(), tabs);
    // Use the ordinary start-tab path for the new engine. The test binary
    // has no signed Gecko bundle and may not submit a URL to this mock slot.
    f.view.update(f.cx, |view, _| view.engine_mut().new_tab(true).unwrap());
    f.redraw();
    let s = f.state();
    assert_eq!(f.tab_ids().len(), tabs.len() + 1);
    assert_eq!(s["active_engine"], "Gecko");
    assert_eq!(s["navigation"]["bound"], false);
    f.keys(&format!("{CMD}-w"));
    assert_eq!(f.tab_ids(), tabs);
    assert_eq!(f.state()["default_engine"], "gecko");
}

/// Settings > Engine with two engines: the choice for new tabs applies at once and is kept,
/// Cmd-T opens the next tab in it, "Reopen in" moves the tab on screen to the other engine,
/// the address pill names the tab's engine, and Gecko is listed as unavailable, not offered.
#[gpui::test]
fn settings_switches_the_engine_for_new_tabs_and_reopens_a_tab(cx: &mut TestAppContext) {
    let mut f = setup_with(cx, "engines", vec![Host::FakeAs { binary: fake_host(), engine: "chromium" }]);
    let ids = f.tab_ids();
    let s = f.state();
    assert_eq!((s["engines"].clone(), s["default_engine"].as_str()), (json!(["fake", "chromium"]), Some("fake")), "{s:#}");
    f.cx.simulate_accessibility_activation();
    f.keys(&format!("{CMD}-,"));
    let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap());
    let labels: Vec<String> = tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .filter(|n| n["aria"]["role"] == "Button")
        .map(|n| n["aria"]["label"].as_str().unwrap_or("").to_owned())
        .collect();
    assert!(labels.iter().any(|l| l == "Chromium"), "{labels:?}");
    assert!(!labels.iter().any(|l| l.starts_with("Gecko")), "{labels:?}");
    assert!(tree.to_string().contains("Gecko: not available"), "{tree}");
    assert!(labels.iter().any(|l| l == "Reopen in Chromium"), "{labels:?}");
    // New tabs in Chromium.
    let view = f.view.clone();
    f.cx.update(|window, cx| view.update(cx, |v, cx| v.apply_option("engine:chromium", window, cx)));
    f.pump();
    let s = f.state();
    assert_eq!(s["default_engine"], "chromium");
    assert!(s["notice"].as_str().unwrap().starts_with("New tabs now open in Chromium"), "{s:#}");
    assert!(std::fs::read_to_string(test_dir("engines").join("settings.json")).unwrap().contains("chromium"));
    f.keys("escape");
    f.keys(&format!("{CMD}-t"));
    f.keys("e r i n . t e s t down enter");
    let s = f.state();
    let new = s["tabs"].as_array().unwrap().iter().find(|t| t["selected"] == true).unwrap().clone();
    assert_eq!((new["engine"].as_str(), f.tab_ids().len()), (Some("chromium"), 5), "{s:#}");
    f.until(10.0, "erin", |v, _| v.engine().address().filter(|a| a.text == "https://erin.test/").map(|_| ()));
    // Engine identity and actions live on the tab, not in the address.
    f.redraw();
    assert!(f.cx.debug_bounds("pill-engine").is_none());
    assert!(f.cx.debug_bounds(leak(format!("tab-engine-{}", new["id"]))).is_some());
    // Reopen the first tab (fake) in Chromium from Settings.
    f.click(leak(format!("tab-{}", ids[0])));
    f.keys(&format!("{CMD}-,"));
    f.cx.update(|window, cx| view.update(cx, |v, cx| v.apply_option("reopen:chromium", window, cx)));
    f.pump();
    let s = f.state();
    let tabs = s["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 5, "{s:#}");
    assert_eq!((tabs[0]["engine"].as_str(), tabs[0]["selected"].as_bool()), (Some("chromium"), Some(true)), "{s:#}");
    assert!(!f.tab_ids().contains(&ids[0]), "the old tab closed");
    assert!(s["notice"].as_str().unwrap().contains("now runs in Chromium"), "{s:#}");
    f.until(10.0, "alice in chromium", |v, _| v.engine().address().filter(|a| a.text == PAGES[0]).map(|_| ()));
    // Gecko: refused, said.
    f.cx.update(|window, cx| view.update(cx, |v, cx| v.apply_option("engine:gecko", window, cx)));
    let s = f.state();
    assert_eq!(s["default_engine"], "chromium");
    assert!(s["notice"].as_str().unwrap().starts_with("Engine not changed"), "{s:#}");
    report("engines", json!({"ui": s["ui"], "tabs": s["tabs"]}));
    assert_eq!(f.page_keys(), 0);
}

#[gpui::test]
fn rapid_sidebar_toggle_preserves_page_address_search_and_settings_focus(cx: &mut TestAppContext) {
    let mut f = setup(cx, "sidebar_focus");
    for (enter, focus) in [("", "page"), ("l", "address"), ("t", "address"), (",", "settings")] {
        if !enter.is_empty() { f.keys(&format!("{CMD}-{enter}")); }
        assert_eq!(f.focus(), focus);
        let before = f.state();
        for expanded in [false, true, false, true] {
            f.keys(&format!("{CMD}-b"));
            let state = f.state();
            assert_eq!(state["expanded"], expanded, "{state}");
            assert_eq!(state["focus"], focus);
            assert_eq!(state["page_keys"], before["page_keys"]);
            assert_eq!(state["address"], before["address"]);
        }
        if !enter.is_empty() { f.keys("escape"); }
    }
}

#[gpui::test]
fn closing_search_skips_a_hidden_sidebar_owner(cx: &mut TestAppContext) {
    let mut f = setup(cx, "hidden_return");
    let id = f.tab_ids()[1];
    f.focus_tab(id);
    f.keys(&format!("{CMD}-l {CMD}-b"));
    f.until_drawn(5., "hidden", |v, _| (v.engine().content_size().0 > 1100).then_some(()));
    f.keys("escape");
    let returned = f.focus();
    f.keys(&format!("{CMD}-b"));
    assert_eq!(f.state()["expanded"], true);
    assert_eq!(returned, "page");
}


#[gpui::test]
fn action_palette_is_local_and_reopens_only_the_selected_tab(cx: &mut TestAppContext) {
    let mut f = setup_with(cx, "actions", vec![Host::FakeAs { binary: fake_host(), engine: "chromium" }]);
    let old = f.tab_ids();
    f.keys(&format!("{CMD}-k"));
    assert_eq!(f.state()["commands"], true);
    f.cx.simulate_input("no-such-command");
    f.keys("enter");
    assert_eq!(f.state()["commands"], true);
    assert_eq!(f.tab_ids(), old);
    assert_eq!(f.state()["address_view"]["editing"], false);
    f.keys(&format!("escape {CMD}-k"));
    f.cx.simulate_input("chromium");
    f.keys("enter");
    assert_eq!(f.state()["commands"], false);
    assert_eq!(f.state()["active_engine"], "Chromium");
    assert_eq!(f.state()["default_engine"], "fake");
    assert_eq!(f.tab_ids().len(), old.len());
    f.keys(&format!("{CMD}-k"));
    f.cx.simulate_input("settings");
    f.keys("enter");
    assert_eq!(f.state()["settings_open"], true);
    f.keys(&format!("escape {CMD}-k {CMD}-l"));
    assert_eq!(f.state()["commands"], false);
    assert_eq!(f.focus(), "address");
}

#[gpui::test]
fn blank_tab_has_search_and_a_way_out_of_hidden_sidebar(cx: &mut TestAppContext) {
    let mut f = setup(cx, "start_surface");
    f.view.update(f.cx, |v, _| v.engine_mut().new_tab(true).unwrap());
    f.until_drawn(6., "start", |v, _| {
        let b = v.engine().browser();
        let tab = b.tab(b.visible()?)?;
        (tab.binding.is_none() && tab.nav.generation() == 0 && tab.nav.pending().is_none()).then_some(())
    });
    assert_eq!(f.state()["surface"], "start");
    assert_eq!(f.state()["navigation_available"], false);
    f.click("nav-back");
    f.click("nav-reload");
    assert!(!f.state()["ui"].as_array().unwrap().iter().any(|a| a == "back" || a == "reload"));
    f.keys(&format!("{CMD}-b"));
    f.until_drawn(4., "hidden", |v, _| (v.engine().content_size().0 > 1100).then_some(()));
    f.click("start-search");
    assert_eq!(f.focus(), "address");
    f.redraw();
    f.click("show-sidebar");
    assert_eq!(f.state()["expanded"], true);
    f.keys("escape");
    assert_eq!(f.state()["surface"], "start");
    f.keys(&format!("{CMD}-l"));
    f.cx.simulate_input("https://first.example/");
    f.keys("enter");
    f.until_drawn(6., "first document", |v, _| {
        let b = v.engine().browser();
        let tab = b.tab(b.visible()?)?;
        (tab.nav.url() == "https://first.example/" && tab.nav.generation() == 1).then_some(())
    });
}

#[gpui::test]
fn empty_strip_experiment_keeps_window_alive(cx: &mut TestAppContext) {
    let f = setup(cx, "empty_strip");
    f.view.update(f.cx, |v, _| {
        // Bypass only the UI policy for closing the last tab, never in the app.
        let engine = v.engine_mut();
        let ids = engine.tabs().iter().map(|t| t.id).collect::<Vec<_>>();
        for id in ids { engine.browser_mut().close_tab(id).unwrap(); }
        engine.tick();
        assert_eq!(engine.browser().visible(), None);
        assert!(engine.tabs().is_empty());
    });
    f.cx.run_until_parked();
    f.view.update(f.cx, |v, _| {
        let engine = v.engine_mut();
        assert!(engine.tabs().is_empty());
        let next = engine.new_tab(true).unwrap();
        assert_eq!(engine.browser().visible(), Some(next));
    });
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn command_arrows_respect_the_editor(cx: &mut TestAppContext) {
    let mut f = setup(cx, "command_arrows");
    f.keys("cmd-left cmd-right");
    f.keys("cmd-l a b c cmd-left x cmd-right y");
    let s = f.state();
    assert_eq!(s["address"], "xabcy");
    f.keys("cmd-shift-left z");
    assert_eq!(f.state()["address"], "z");
    f.keys("escape cmd-, cmd-left cmd-right escape");
    let s = f.state();
    let moves: Vec<_> = s["ui"].as_array().unwrap().iter().filter_map(Value::as_str)
        .filter(|s| matches!(*s, "back" | "forward")).collect();
    assert_eq!(moves, ["back", "forward"]);
}

#[gpui::test]
fn tab_menu_targets_the_focused_row_and_keeps_default(cx: &mut TestAppContext) {
    let mut f = setup(cx, "tab_menu");
    let id = f.tab_ids()[1];
    let default = f.state()["default_engine"].clone();
    f.focus_tab(id);
    f.keys("shift-f10");
    let s = f.state();
    assert_eq!(s["tab_actions"], true);
    assert_eq!(s["menu_tab"], id);
    f.keys("escape");
    assert_eq!(f.state()["tab_actions"], false);
    f.click(leak(format!("tab-engine-{id}")));
    assert_eq!(f.state()["tab_actions"], true);
    f.click("command-close");
    assert!(!f.tab_ids().contains(&id));
    assert_eq!(f.state()["default_engine"], default);
}

#[gpui::test]
fn secondary_click_and_leading_close_are_explicit(cx: &mut TestAppContext) {
    let mut f = setup(cx, "leading_close");
    let id = f.tab_ids()[1];
    let row = leak(format!("tab-{id}"));
    let close = leak(format!("tab-close-{id}"));
    let b = f.cx.debug_bounds(row).unwrap();
    f.cx.simulate_mouse_down(b.center(), gpui::MouseButton::Right, Modifiers::none());
    f.cx.simulate_mouse_up(b.center(), gpui::MouseButton::Right, Modifiers::none());
    f.pump();
    assert_eq!(f.state()["tab_actions"], true);
    assert_eq!(f.state()["menu_tab"], id);
    assert!(f.state()["context_anchor"].is_array());
    assert!(f.state()["context_rows"].as_array().unwrap().iter().any(|id| id == "close"));
    f.keys("escape");
    assert!(f.state()["context_anchor"].is_null());
    let view = f.view.clone();
    f.cx.update(|window, cx| view.update(cx, |v, cx| v.apply_option("tabstyle:close", window, cx)));
    f.cx.simulate_mouse_move(gpui::point(gpui::px(81.), gpui::px(40.)), None, Modifiers::none());
    f.pump();
    f.redraw();
    assert!(f.cx.debug_bounds(close).is_none());
    f.cx.simulate_mouse_move(b.center(), None, Modifiers::none());
    f.pump();
    f.redraw();
    assert_eq!(f.state()["hovered_tab"], id);
    f.click(close);
    assert!(!f.tab_ids().contains(&id));
}

#[gpui::test]
fn compact_tabs_keep_targets_stable_and_secondary_click_can_close_one_row(cx: &mut TestAppContext) {
    let mut f = setup(cx, "compact_targets");
    let ids = f.tab_ids();
    let id = ids[1];
    let row = leak(format!("tab-{id}"));
    let button = leak(format!("tab-engine-{id}"));
    let close = leak(format!("tab-close-{id}"));
    let tab = f.cx.debug_bounds(row).unwrap();
    let engine = f.cx.debug_bounds(button).unwrap();
    let cross = f.cx.debug_bounds(close).unwrap();
    assert_eq!(tab.size.height, gpui::px(36.));
    let well = f.cx.debug_bounds(leak(format!("tab-well-{id}"))).unwrap();
    assert_eq!(well.origin.x - tab.origin.x, gpui::px(2.));
    assert_eq!(well.origin.y - tab.origin.y, gpui::px(2.));
    assert_eq!(well.center().y, tab.center().y);
    assert_eq!(well.size.width, gpui::px(32.));
    assert_eq!(well.size.height, well.size.width);
    assert_eq!(engine.center(), well.center());
    for hit in [engine, cross] {
        assert!(hit.size.width >= gpui::px(28.) && hit.size.height >= gpui::px(28.));
        assert!(tab.contains(&hit.center()));
    }
    f.cx.simulate_mouse_move(tab.center(), None, Modifiers::none());
    f.pump();
    f.redraw();
    assert_eq!(f.cx.debug_bounds(button), Some(engine));
    assert_eq!(f.cx.debug_bounds(close), Some(cross));
    f.cx.simulate_mouse_down(tab.center(), gpui::MouseButton::Right, Modifiers::none());
    f.cx.simulate_mouse_up(tab.center(), gpui::MouseButton::Right, Modifiers::none());
    f.pump();
    f.redraw();
    assert_eq!(f.state()["menu_tab"], id);
    f.click("command-close");
    assert_eq!(f.tab_ids(), ids.into_iter().filter(|n| *n != id).collect::<Vec<_>>());
    assert!(f.state()["context_anchor"].is_null());
}

#[gpui::test]
fn settings_dialog_traps_focus_and_does_not_activate_background_tabs(cx: &mut TestAppContext) {
    let mut f = setup(cx, "modal_focus");
    let tabs = f.tab_ids();
    let before = f.state()["tabs"].clone();
    f.click("settings-button");
    assert_eq!(f.state()["settings_section"], "General");
    f.keys("shift-tab");
    assert_eq!(f.focus(), "option:done");
    f.keys("tab");
    assert_eq!(f.focus(), "option:section:general");
    f.keys("shift-tab");
    assert_eq!(f.focus(), "option:done");
    f.keys("tab f6 ctrl-tab");
    assert_eq!(f.focus(), "option:section:general");
    assert_eq!(f.state()["tabs"], before);
    assert_eq!(f.page_keys(), 0);
    f.click("option-section:appearance");
    assert_eq!(f.state()["settings_section"], "Appearance");
    f.click("option-toggle:motion");
    f.click("option-toggle:close");
    let saved = axio_shell_ui::prefs::Prefs::load(&test_dir("modal_focus"));
    assert_eq!(saved.motion, axio_shell_ui::prefs::Motion::Reduce);
    assert!(saved.leading_close);
    f.click("option-section:about");
    assert_eq!(f.state()["settings_section"], "About");
    f.click("option-done");
    assert_eq!(f.focus(), "page");
    assert_eq!(f.tab_ids(), tabs);
    // Clicking the backdrop over a sidebar row must only dismiss Settings.
    f.keys(&format!("{CMD}-,"));
    let origin = f.cx.debug_bounds("settings-backdrop").unwrap().origin;
    f.cx.simulate_click(origin + gpui::point(gpui::px(7.), gpui::px(122.)), Modifiers::none());
    f.pump();
    assert_eq!(f.state()["settings_open"], false);
    assert_eq!(f.tab_ids(), tabs);
    assert_eq!(f.state()["tabs"], before);
}

#[gpui::test]
fn settings_search_choice_and_keyboard_switches_are_local(cx: &mut TestAppContext) {
    // An empty override selects the application's normal search choices.
    // The test changes a preference without navigating or issuing a search.
    let mut f = setup_search(cx, "modal_search", Vec::new(), "");
    f.cx.simulate_accessibility_activation();
    f.keys(&format!("{CMD}-,"));
    {
        // Each search provider is a named button, with its mark beside the name.
        let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap());
        let nodes = tree["nodes"].as_object().unwrap();
        for name in ["DuckDuckGo", "Google", "Startpage"] {
            assert_eq!(nodes.values().filter(|n| n["aria"]["role"] == "Button" && n["aria"]["label"] == name).count(), 1, "{name}");
        }
    }
    f.click("option-search:startpage");
    assert!(f.state()["notice"].as_str().unwrap().contains("Startpage"));
    f.click("option-section:appearance");
    let tree: Value = f.cx.update(|window, _| serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap());
    let nodes = tree["nodes"].as_object().unwrap();
    assert!(nodes.values().any(|n| n["aria"]["role"] == "Dialog" && n["aria"]["label"] == "Settings"));
    assert_eq!(nodes.values().filter(|n| n["aria"]["role"] == "Switch").count(), 3);
    // The theme choices carry a mark each and keep their names for a screen reader.
    for name in ["System", "Light", "Dark"] {
        assert_eq!(nodes.values().filter(|n| n["aria"]["role"] == "Button" && n["aria"]["label"] == name).count(), 1, "{name}");
    }
    for id in ["option-appearance:system", "option-appearance:light", "option-appearance:dark"] {
        let b = f.cx.debug_bounds(id).unwrap_or_else(|| panic!("no {id}"));
        assert!(b.size.width >= gpui::px(60.) && b.size.height >= gpui::px(28.), "{id} {b:?}");
    }
    f.keys("tab tab tab tab tab");
    assert_eq!(f.focus(), "option:toggle:motion");
    f.keys("space tab enter");
    assert_eq!(f.focus(), "option:toggle:sidebar");
    let prefs = axio_shell_ui::prefs::Prefs::load(&test_dir("modal_search"));
    assert_eq!(prefs.motion, axio_shell_ui::prefs::Motion::Reduce);
    assert!(prefs.sidebar_hidden);
    f.keys("escape");
    assert_eq!(f.focus(), "page");
    assert_eq!(f.page_keys(), 0);
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn mac_zoom_actions_leave_page_input_and_modal_editing_alone(cx: &mut TestAppContext) {
    let mut f = setup(cx, "zoom_shortcuts");
    let tabs = f.tab_ids();
    f.keys("cmd-= cmd-shift-= cmd-+ cmd-- cmd-0");
    let state = f.state();
    let zooms = |s: &Value| s["ui"].as_array().unwrap().iter().filter_map(|v| v.as_str()?.strip_prefix("zoom ").map(String::from)).collect::<Vec<_>>();
    assert_eq!(zooms(&state), ["In", "In", "In", "Out", "Reset"]);
    assert_eq!(state["page_inputs"], json!([]));
    assert_eq!(f.tab_ids(), tabs);
    assert_eq!(f.page_keys(), 0);
    f.keys("cmd-l a cmd-= cmd-- cmd-0");
    assert_eq!(f.state()["address"], "a");
    f.keys("cmd-, cmd-+ cmd-- cmd-0");
    assert_eq!(f.state()["page_inputs"], state["page_inputs"]);
    assert_eq!(zooms(&f.state()), zooms(&state));
}

/// The engine mark after a tab's title lists the engines the tab can move to, at the pointer:
/// nothing else is in that list, and the row's leading icon opens the tab's menu there too.
#[gpui::test]
fn engine_mark_lists_only_engines_at_the_pointer(cx: &mut TestAppContext) {
    let extra = ["chromium", "webkit"].map(|engine| Host::FakeAs { engine, binary: fake_host() });
    let mut f = setup_with(cx, "engine_switcher", extra.into());
    let view = f.view.clone();
    f.cx.update(|window, cx| view.update(cx, |v, cx| v.apply_option("reopen:chromium", window, cx)));
    f.until(10.0, "first tab in chromium", |v, _| (v.engine().visible_engine() == Some("Chromium")).then_some(()));
    f.keys("escape");
    f.redraw();
    let ids = f.tab_ids();
    let id = *ids.iter().find(|id| f.cx.debug_bounds(leak(format!("tab-engine-switch-{id}"))).is_some())
        .expect("a row with an engine mark");
    let default = f.state()["default_engine"].clone();
    let mark = f.cx.debug_bounds(leak(format!("tab-engine-switch-{id}"))).unwrap();
    let row = f.cx.debug_bounds(leak(format!("tab-{id}"))).unwrap();
    assert!(mark.size.width >= gpui::px(24.) && row.contains(&mark.center()));
    f.click(leak(format!("tab-engine-switch-{id}")));
    let s = f.state();
    assert_eq!((s["engine_menu"].as_bool(), s["tab_actions"].as_bool(), s["menu_tab"].as_u64()), (Some(true), Some(true), Some(id)), "{s:#}");
    assert!(s["context_anchor"].is_array(), "{s:#}");
    let rows: Vec<String> = s["context_rows"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_owned()).collect();
    assert!(!rows.is_empty() && rows.iter().all(|r| r.starts_with("reopen:")), "{rows:?}");
    assert!(f.cx.debug_bounds("command-close").is_none());
    f.keys("escape");
    let s = f.state();
    assert_eq!((s["engine_menu"].as_bool(), s["tab_actions"].as_bool()), (Some(false), Some(false)), "{s:#}");
    assert!(s["context_anchor"].is_null());
    // One press on a listed engine reopens this tab there. The default for new tabs stays.
    f.click(leak(format!("tab-engine-switch-{id}")));
    let target = f.state()["context_rows"][0].as_str().unwrap().to_owned();
    f.click(leak(format!("command-{target}")));
    let wanted = ui_engine_label(&target[7..]);
    f.until(10.0, "reopened", |v, _| (v.engine().visible_engine() == Some(wanted)).then_some(()));
    let s = f.state();
    assert_eq!(s["default_engine"], default, "{s:#}");
    assert_eq!(s["engine_menu"], false);
    assert_eq!(f.tab_ids().len(), ids.len());
    // The leading icon: the tab's menu at the pointer, with Close in it.
    let id = f.tab_ids()[1];
    f.click(leak(format!("tab-engine-{id}")));
    let s = f.state();
    assert_eq!((s["engine_menu"].as_bool(), s["tab_actions"].as_bool()), (Some(false), Some(true)), "{s:#}");
    assert!(s["context_anchor"].is_array(), "{s:#}");
    assert!(s["context_rows"].as_array().unwrap().iter().any(|r| r == "close"));
    f.keys("escape");
}

fn ui_engine_label(key: &str) -> &'static str {
    match key {
        "chromium" => "Chromium",
        "webkit" => "WebKit",
        "gecko" => "Gecko",
        _ => "fake",
    }
}

/// A tab row dragged over the page: where no pair can be made (this window's software page
/// has one pane) there is no drop zone and a release changes nothing; Esc ends a drag where
/// it started; a drag onto another row still reorders.
#[gpui::test]
fn dragging_a_tab_over_the_page_without_a_zone_changes_nothing(cx: &mut TestAppContext) {
    let mut f = setup(cx, "drag_page");
    let ids = f.tab_ids();
    let selected = selected_id(&f.state());
    let from = f.cx.debug_bounds(leak(format!("tab-{}", ids[2]))).unwrap().center();
    let page = f.cx.debug_bounds("page").unwrap();
    let to = gpui::point(page.origin.x + page.size.width * 0.8, page.center().y);
    let drag = |f: &mut Fx, to: gpui::Point<gpui::Pixels>| {
        f.cx.simulate_mouse_down(from, gpui::MouseButton::Left, Modifiers::none());
        for i in 1..=6 {
            let p = gpui::point(from.x + (to.x - from.x) * (i as f32 / 6.), from.y + (to.y - from.y) * (i as f32 / 6.));
            f.cx.simulate_mouse_move(p, gpui::MouseButton::Left, Modifiers::none());
        }
        f.pump();
        f.redraw();
    };
    drag(&mut f, to);
    let s = f.state();
    assert_eq!(s["dragging_tab"], ids[2], "{s:#}");
    assert!(s["split_drop"].is_null(), "{s:#}");
    assert!(f.cx.debug_bounds("split-drop").is_none(), "no zone where no pair can be made");
    f.cx.simulate_mouse_up(to, gpui::MouseButton::Left, Modifiers::none());
    f.pump();
    f.redraw();
    let s = f.state();
    assert_eq!(f.tab_ids(), ids, "{s:#}");
    assert_eq!(selected_id(&s), selected);
    assert!(s["dragging_tab"].is_null() && s["split"].is_null(), "{s:#}");
    // Esc during a drag: over another row, where a release would have moved the tab.
    let other = f.cx.debug_bounds(leak(format!("tab-{}", ids[0]))).unwrap().center();
    drag(&mut f, other);
    assert_eq!(f.state()["dragging_tab"], ids[2]);
    f.keys("escape");
    f.cx.simulate_mouse_up(other, gpui::MouseButton::Left, Modifiers::none());
    f.pump();
    f.redraw();
    let s = f.state();
    assert!(s["dragging_tab"].is_null(), "{s:#}");
    assert_eq!(f.tab_ids(), ids, "{s:#}");
    assert!(s["ui"].as_array().unwrap().iter().any(|l| l == "drag_cancelled"), "{s:#}");
    // The same drag without Esc reorders, as before.
    drag(&mut f, other);
    f.cx.simulate_mouse_up(other, gpui::MouseButton::Left, Modifiers::none());
    f.pump();
    assert_eq!(f.tab_ids(), vec![ids[2], ids[0], ids[1], ids[3]]);
}

fn split_fixture<'a>(cx: &'a mut TestAppContext, name: &str, extra: Vec<Host>) -> Fx<'a> {
    let mut f = setup_with(cx, name, extra);
    f.cx.simulate_accessibility_activation();
    f.view.update(f.cx, |v, _| {
        if let Content::Image(shared) = v.engine().content() {
            shared.test_split.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    // The host can leave a hidden document covered until it has first been selected.
    for i in [2, 1, 0] {
        let id = f.tab_ids()[i];
        f.click(leak(format!("tab-{id}")));
        f.until(10., "fixture page uncovered", |v, _| {
            let row = &v.engine().tabs()[i];
            (row.selected && !row.covered && !row.host.is_empty()).then_some(())
        });
    }
    f.redraw();
    f
}

impl Fx<'_> {
    fn ax_nodes(&mut self) -> Vec<Value> {
        let tree: Value = self.cx.update(|w, _| serde_json::from_str(&w.debug_a11y_tree_json().unwrap()).unwrap());
        tree["nodes"].as_object().unwrap().values().map(|n| n["aria"].clone()).collect()
    }

    fn drag_to_page(&mut self, id: u64, fraction: f32) -> gpui::Point<gpui::Pixels> {
        let from = self.cx.debug_bounds(leak(format!("tab-{id}"))).unwrap().center();
        let page = self.cx.debug_bounds("page").unwrap();
        let to = gpui::point(page.origin.x + page.size.width * fraction, page.center().y);
        self.cx.simulate_mouse_down(from, gpui::MouseButton::Left, Modifiers::none());
        // Mount the overlay before moving across it, just as a real frame would.
        self.cx.simulate_mouse_move(from + gpui::point(gpui::px(12.), gpui::px(0.)), gpui::MouseButton::Left, Modifiers::none());
        self.redraw();
        self.cx.simulate_mouse_move(to, gpui::MouseButton::Left, Modifiers::none());
        self.redraw();
        assert_eq!(self.state()["dragging_tab"], id);
        to
    }

    fn release(&mut self, to: gpui::Point<gpui::Pixels>) {
        self.cx.simulate_mouse_up(to, gpui::MouseButton::Left, Modifiers::none());
        self.redraw();
        assert!(self.state()["dragging_tab"].is_null());
        assert!(self.cx.debug_bounds("split-drop").is_none());
    }
}

#[gpui::test]
fn split_drag_background_left_cancel_and_no_third_pane(cx: &mut TestAppContext) {
    let mut f = split_fixture(cx, "split_left", vec![]);
    let ids = f.tab_ids();
    let middle = f.drag_to_page(ids[2], 0.5);
    assert!(f.cx.debug_bounds("split-drop").is_some());
    assert!(f.state()["split_drop"].is_null());
    f.release(middle);
    assert!(f.state()["split"].is_null());
    let right = f.drag_to_page(ids[2], 0.8);
    assert_eq!(f.state()["split_drop"], 1);
    f.keys("escape");
    f.release(right);
    assert!(f.state()["split"].is_null());
    let left = f.drag_to_page(ids[2], 0.2);
    assert_eq!(f.state()["split_drop"], 0);
    assert!(f.cx.debug_bounds("split-zone-left").unwrap().size.width > f.cx.debug_bounds("split-zone-right").unwrap().size.width);
    f.release(left);
    let s = f.state();
    assert_eq!(s["split"]["panes"], json!([ids[2], ids[0]]), "{s:#}");
    let widths = &s["split"]["widths"];
    assert!(widths[0].as_u64().unwrap().abs_diff(widths[1].as_u64().unwrap()) <= 1);
    assert_eq!(selected_id(&s), ids[0]);
    assert_eq!(f.focus(), "page");
    let third = f.drag_to_page(ids[1], 0.8);
    assert!(f.cx.debug_bounds("split-drop").is_none());
    f.release(third);
    assert_eq!(f.state()["split"]["panes"], s["split"]["panes"]);
    assert_eq!(f.tab_ids(), ids);
    assert_eq!(f.page_keys(), 0);
}

#[gpui::test]
fn split_drag_active_right_names_partner_and_never_substitutes(cx: &mut TestAppContext) {
    let mut f = split_fixture(cx, "split_right", vec![]);
    let ids = f.tab_ids();
    let right = f.drag_to_page(ids[0], 0.8);
    assert_eq!(f.state()["split_drop"], 1);
    assert!(f.ax_nodes().iter().any(|a| a["label"].as_str().is_some_and(|s| s.starts_with("With tab 2 · "))));
    let view = f.view.clone();
    f.cx.update(|w, cx| view.update(cx, |v, cx| v.close_tab(native_shell::TabId(ids[1]), w, cx)));
    f.redraw();
    assert!(f.cx.debug_bounds("split-drop").is_none());
    f.release(right);
    assert!(f.state()["split"].is_null());
    let right = f.drag_to_page(ids[0], 0.8);
    f.release(right);
    let s = f.state();
    assert_eq!(s["split"]["panes"], json!([ids[2], ids[0]]), "{s:#}");
    assert_eq!(selected_id(&s), ids[0]);
    assert_eq!(f.tab_ids(), vec![ids[0], ids[2], ids[3]]);
    assert_eq!(f.focus(), "page");
    assert_eq!(f.page_keys(), 0);
}

fn has_ax_click(node: &Value) -> bool {
    node["on_action"].as_array().is_some_and(|actions| actions.iter().any(|a| a == "Click"))
}

#[gpui::test]
fn keyboard_engine_list_exposes_profile_boundary_and_returns_focus(cx: &mut TestAppContext) {
    let extra = ["chromium", "webkit"].map(|engine| Host::FakeAs { engine, binary: fake_host() });
    let mut f = setup_with(cx, "engine_ax", extra.into());
    f.cx.simulate_accessibility_activation();
    f.keys(&format!("{CMD}-k"));
    f.cx.simulate_input("chromium");
    f.keys("enter");
    f.until(10., "first tab in Chromium", |v, _| {
        (v.engine().visible_engine() == Some("Chromium") && !v.engine().tabs()[0].covered).then_some(())
    });
    let id = selected_id(&f.state());
    let default = f.state()["default_engine"].clone();
    f.focus_tab(id);
    f.keys("right");
    let s = f.state();
    assert_eq!(s["engine_menu"], true, "{s:#}");
    assert_eq!(s["menu_tab"], id);
    let options = s["context_rows"].as_array().unwrap();
    assert_eq!(options, &[json!("reopen:webkit")]);
    let nodes = f.ax_nodes();
    let button = |n: &Value| n["role"] == "Button" && n["label"] == "This tab uses Chromium. Switch engine";
    assert!(nodes.iter().any(|n| button(n) && n["expanded"] == true && has_ax_click(n)), "{nodes:#?}");
    let list = nodes.iter().find(|n| n["role"] == "ListBox" && n["label"] == "Switch engine for this tab").unwrap();
    let description = list["description"].as_str().unwrap();
    for phrase in ["Chromium", "alice.test", "Only the address moves", "separate profiles", "Address bar history is shared"] {
        assert!(description.contains(phrase), "{description}");
    }
    let row = nodes.iter().find(|n| n["role"] == "ListBoxOption" && n["label"] == "Reopen this tab in WebKit").unwrap();
    assert!(has_ax_click(row) && row["position_in_set"] == 1 && row["size_of_set"] == 1, "{row:#}");
    f.keys("escape");
    assert_eq!(f.focus(), format!("tab:{id}"));
    assert!(f.ax_nodes().iter().any(|n| button(n) && n["expanded"] == false));
    // Leave alice.test behind in Chromium. It must still be a history suggestion
    // after switching to WebKit, even though no open tab has that address.
    f.keys(&format!("{CMD}-l e r i n . t e s t down enter"));
    f.until(10., "second fixture committed", |v, _| {
        v.engine().address().filter(|a| a.text == "https://erin.test/" && !a.covered).map(|_| ())
    });
    f.focus_tab(id);
    f.keys("right enter");
    f.until(10., "keyboard switch", |v, _| (v.engine().visible_engine() == Some("WebKit")).then_some(()));
    assert_eq!(f.state()["default_engine"], default);
    assert_eq!(f.focus(), "page");
    f.keys(&format!("{CMD}-l a l i c e"));
    assert!(f.view.update(f.cx, |v, _| v.suggestions().iter().any(|s|
        s.url == PAGES[0] && matches!(s.kind, native_shell::omnibox::SuggestionKind::History))));
    f.keys("escape");
    assert_eq!(f.page_keys(), 0);
}

#[gpui::test]
fn split_action_has_ax_press_in_both_menus_and_keyboard_can_join(cx: &mut TestAppContext) {
    let mut f = split_fixture(cx, "split_ax", vec![]);
    let ids = f.tab_ids();
    let split = |a: &Value| a["role"] == "ListBoxOption" && a["label"] == "Split view with tab 2" && has_ax_click(a);
    f.keys(&format!("{CMD}-k"));
    assert!(f.ax_nodes().iter().any(split));
    f.keys("escape");
    f.click(leak(format!("tab-engine-{}", ids[0])));
    assert!(f.ax_nodes().iter().any(split));
    f.click("command-split");
    assert_eq!(f.state()["split"]["panes"], json!([ids[0], ids[1]]));
    f.keys(&format!("{CMD}-k e n d"));
    assert!(f.ax_nodes().iter().any(|n| n["label"] == "End split view" && has_ax_click(n)));
    f.keys("enter");
    assert!(f.state()["split"].is_null());
    assert_eq!(f.focus(), "page");
    assert_eq!(f.page_keys(), 0);
}

#[gpui::test]
fn engine_change_in_a_dropped_split_preserves_partner_side_focus_and_tab_order(cx: &mut TestAppContext) {
    let extra = ["chromium", "webkit"].map(|engine| Host::FakeAs { engine, binary: fake_host() });
    let mut f = split_fixture(cx, "split_reopen", extra.into());
    let mut ids = f.tab_ids();
    let left = f.drag_to_page(ids[2], 0.2);
    f.release(left);
    let initial = f.state();
    assert_eq!(initial["split"]["panes"], json!([ids[2], ids[0]]));
    f.keys(&format!("{CMD}-k"));
    f.cx.simulate_input("chromium");
    f.keys("enter");
    for engine in ["Chromium", "WebKit"] {
        if engine == "WebKit" {
            f.click(leak(format!("tab-engine-switch-{}", ids[0])));
            f.click("command-reopen:webkit");
        }
        f.until(10., "replacement loaded", |v, _| {
            (v.engine().visible_engine() == Some(engine) && !v.engine().tabs()[0].covered).then_some(())
        });
        let s = f.state();
        ids[0] = selected_id(&s);
        assert_eq!(f.tab_ids(), ids);
        assert_eq!(s["address"], PAGES[0]);
        assert_eq!(s["split"]["panes"], json!([ids[2], ids[0]]), "{s:#}");
        assert_eq!(s["split"]["widths"], initial["split"]["widths"]);
        assert_eq!(s["default_engine"], initial["default_engine"]);
        assert_eq!(f.focus(), "page");
    }
}
