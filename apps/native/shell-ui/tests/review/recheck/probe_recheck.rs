//! Re-check probes for fix round 1 of the GPUI window (M2.1), author head 451ec84aa.
//! Bypass and regression hunts around the eight first-round findings. GPUI's test
//! platform with the fake host, like the first review:
//!
//!   cargo build -p native-engine --bin axio-fake-host      (repo root, same target dir)
//!   cargo test --features test-support --test review_recheck -- --test-threads=1 --nocapture
//!
//! Each prints a `RECHECK {json}` line with what it saw. A test that fails is a finding; a
//! test that passes confirms the fix against that bypass.

#[path = "../common.rs"]
mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axio_shell_ui::engine::PageKey;
use axio_shell_ui::model;
use axio_shell_ui::ui::IDLE_FALLBACK;
use common::*;
use gpui::TestAppContext;
use native_compositor::input::Routed;
use native_engine::channel::Wake;
use native_shell::TabId;
use serde_json::{Value, json};

fn recheck(what: &str, v: Value) {
    eprintln!("RECHECK {}", json!({"probe": what, "observed": v}));
}

/// The window's refresh loop (`ShellView::start_ticking`), step by step: a refresh, GPUI's
/// render and paint, then the sleep the loop would take: 8 ms while busy, otherwise until
/// one of the engine's two `Wake`s rings or `IDLE_FALLBACK` passes.
struct Loop {
    wakers: Vec<Arc<Wake>>,
}

impl Loop {
    fn new(f: &mut Fx) -> Loop {
        Loop { wakers: f.view.update(f.cx, |v, _| v.engine().wakers()) }
    }

    /// One turn. Returns (the delay the window chose, how long it really slept).
    fn turn(&self, f: &mut Fx) -> (Duration, Duration) {
        let seen: Vec<u64> = self.wakers.iter().map(|w| w.count()).collect();
        let delay = f.pump();
        let began = Instant::now();
        if delay >= IDLE_FALLBACK {
            while began.elapsed() < delay && self.wakers.iter().zip(&seen).all(|(w, s)| w.count() == *s) {
                std::thread::sleep(Duration::from_millis(1));
            }
        } else {
            std::thread::sleep(delay);
        }
        (delay, began.elapsed())
    }
}

fn page_key(f: &mut Fx) -> Routed {
    f.view.update(f.cx, |v, _| v.engine_mut().page_key(PageKey { code: 0x07_0004, modifiers: 0, text: "a".into(), repeat: false, up: false }))
}

/// Fix 7 (the idle loop) against the compositor's input rule ("nothing reaches a page
/// that is not showing its committed document", input.rs): a frame counts as displayed
/// only when a refresh after GPUI painted it polls the backend. If the window went to
/// sleep before that refresh, keys to the page on screen would be dropped until a host
/// message or the 1 s fallback. It does not: this passes.
#[gpui::test]
fn r1_a_key_reaches_the_page_as_soon_as_the_idle_window_shows_it(cx: &mut TestAppContext) {
    let mut f = setup(cx, "r1");
    f.settle();
    let lp = Loop::new(&mut f);
    let ids = f.tab_ids();
    // The user loads another page in the visible tab.
    f.cx.write_to_clipboard(gpui::ClipboardItem::new_string("https://erin.test/".to_owned()));
    f.keys(&format!("{CMD}-l"));
    f.keys(&format!("{CMD}-v"));
    f.keys_no_refresh("enter");
    let began = Instant::now();
    let mut idle_at = None;
    let mut first = None;
    let mut routed_at = None;
    let mut sleeps = Vec::new();
    while began.elapsed() < Duration::from_secs(8) {
        let (delay, slept) = lp.turn(&mut f);
        let s = f.state();
        let shown = s["compositor"]["address"] == "https://erin.test/" && s["compositor"]["covered"] == false;
        if delay >= IDLE_FALLBACK && shown && idle_at.is_none() {
            // The window is idle with erin.test on screen, uncovered: the first key.
            idle_at = Some(began.elapsed());
            first = Some(format!("{:?}", page_key(&mut f)));
        }
        if idle_at.is_some() {
            sleeps.push(slept.as_millis() as u64);
            if matches!(page_key(&mut f), Routed::Page { .. }) {
                routed_at = Some(began.elapsed());
                break;
            }
        }
    }
    let lost_ms = match (idle_at, routed_at) {
        (Some(a), Some(b)) => Some((b - a).as_millis() as u64),
        _ => None,
    };
    let shown = json!({
        "tab": ids[0], "window_idle_with_page_shown_after_ms": idle_at.map(|d| d.as_millis() as u64),
        "first_key_when_idle": first, "keys_dropped_for_ms": lost_ms, "loop_sleeps_ms": sleeps,
        "fake_host_heartbeat_ms": 200, "real_host_heartbeat_ms": 1000, "idle_fallback_ms": IDLE_FALLBACK.as_millis() as u64,
    });
    recheck("r1_input_after_navigation", shown.clone());
    assert!(idle_at.is_some(), "the window never went idle with the page shown: {shown:#}");
    assert!(
        first.as_deref().is_some_and(|r| r.starts_with("Page")),
        "the window is idle and shows the committed page uncovered, so a key reaches it: {shown:#}"
    );
}

/// I1 and the wake change (channel.rs 502132418, shell-ui's 1 s fallback): how long the
/// idle window takes to show a host that exited and one that hung. The supervisor kills a
/// silent host after `quiet_kill` (6 s); the idle loop may add up to `IDLE_FALLBACK`.
#[gpui::test]
fn r2_an_idle_window_notices_a_dead_and_a_hung_host_within_the_deadline(cx: &mut TestAppContext) {
    // The crash panel: the tab's row is covered again (it was uncovered while idle).
    let crashed = |f: &mut Fx| f.view.update(f.cx, |v, _| v.engine().tabs().first().is_some_and(|t| t.covered));
    let mut observed = serde_json::Map::new();
    for case in ["exit", "hang", "stop_heartbeat"] {
        let mut f = setup(cx, &format!("r2-{case}"));
        f.settle();
        let lp = Loop::new(&mut f);
        // A few idle turns first: the loop is asleep when the host fails.
        for _ in 0..3 {
            lp.turn(&mut f);
        }
        let ids = f.tab_ids();
        let command = match case {
            "exit" => json!({"exit": 3}),
            "hang" => json!({"hang": true}),
            _ => json!({"stop_heartbeat": true}),
        };
        f.view.update(f.cx, |v, _| {
            v.engine_mut().browser_mut().shell_mut().test_command(TabId(ids[0]), native_engine::Command::Test(command));
        });
        let began = Instant::now();
        let mut turns = 0;
        while !crashed(&mut f) && began.elapsed() < Duration::from_secs(12) {
            lp.turn(&mut f);
            turns += 1;
        }
        let took = began.elapsed();
        // Does the window ever sleep again while the panel is shown?
        let mut delays = Vec::new();
        for _ in 0..40 {
            delays.push(lp.turn(&mut f).0.as_millis() as u64);
        }
        let s = f.state();
        observed.insert(
            case.into(),
            json!({"noticed": crashed(&mut f), "after_ms": took.as_millis() as u64, "loop_turns": turns,
                   "page_covered": s["compositor"]["covered"], "busy_after": s["busy"],
                   "refresh_delays_ms_after": {"min": delays.iter().min(), "max": delays.iter().max()},
                   "events": s["events"].as_array().map(|a| a.iter().take(3).cloned().collect::<Vec<_>>())}),
        );
    }
    let shown = Value::Object(observed);
    recheck("r2_host_failure_latency", shown.clone());
    assert!(shown["exit"]["noticed"] == true && shown["exit"]["after_ms"].as_u64().unwrap() < 500, "a host exit wakes the window: {shown:#}");
    for case in ["hang", "stop_heartbeat"] {
        let ms = shown[case]["after_ms"].as_u64().unwrap();
        assert!(shown[case]["noticed"] == true && ms < 6000 + 1000 + 300, "{case}: quiet_kill (6 s) plus at most the idle fallback: {shown:#}");
    }
}

/// Fix 6 (the alert is the active descendant while shown): after a refusal the rows stay
/// in the list and Down still moves the highlight, but the alert keeps the screen
/// reader's focus (`claim_rows` is false while `refused` is set, and `menu_down` does not
/// clear it). Enter then opens a row the screen reader never read.
#[gpui::test]
fn r3_after_a_refusal_the_highlighted_row_is_the_screen_readers_focus(cx: &mut TestAppContext) {
    let mut f = setup(cx, "r3");
    f.settle();
    f.cx.simulate_accessibility_activation();
    // The visible tab is at a page with a path; the user then types that path alone, which
    // the rules refuse as a local file while the open tab (and history) still match it.
    f.cx.write_to_clipboard(gpui::ClipboardItem::new_string("https://alice.test/docs/readme.txt".to_owned()));
    f.keys(&format!("{CMD}-l"));
    f.keys(&format!("{CMD}-v"));
    f.keys("enter");
    f.until(10.0, "readme shown", |v, _| {
        let r = v.engine().compositor().last_report().cloned().unwrap_or_default();
        (r.address == "https://alice.test/docs/readme.txt" && !r.covered && !v.engine().busy()).then_some(())
    });
    f.cx.write_to_clipboard(gpui::ClipboardItem::new_string("/docs/readme.txt".to_owned()));
    f.keys(&format!("{CMD}-l"));
    f.keys(&format!("{CMD}-v"));
    f.keys("enter");
    let refused = f.state()["refused"].clone();
    let rows_after_refusal = f.view.update(f.cx, |v, _| v.suggestions().len());
    let active = |tree: &Value| tree["active_descendant_focus"].as_str().map(|k| tree["nodes"][k]["aria"].clone()).unwrap_or_default();
    let tree0 = f.tree();
    f.keys("down");
    let tree1 = f.tree();
    let options: Vec<Value> = nodes_with_role(&tree1, "ListBoxOption").iter().map(|n| n["aria"].clone()).collect();
    let selected = options.iter().find(|o| o["selected"] == true).cloned();
    let cursor = f.state()["menu_cursor"].clone();
    // What Enter does with the row the screen reader was not told about.
    f.keys("enter");
    let ui = f.state()["ui"].clone();
    let last = ui.as_array().and_then(|a| a.last().cloned()).unwrap_or_default();
    let shown = json!({
        "refused": refused, "rows_after_refusal": rows_after_refusal,
        "active_descendant_after_refusal": active(&tree0)["label"], "menu_cursor_after_down": cursor,
        "highlighted_row": selected.as_ref().map(|s| s["label"].clone()),
        "active_descendant_after_down": {"role": active(&tree1)["role"], "label": active(&tree1)["label"]},
        "enter_then_did": last,
    });
    recheck("r3_refusal_then_down", shown.clone());
    assert!(refused.is_string(), "/docs/readme.txt is refused: {shown:#}");
    assert!(selected.is_some(), "Down highlights a row after the refusal: {shown:#}");
    if let Some(selected) = selected {
        assert_eq!(
            active(&tree1)["label"], selected["label"],
            "Down moved the highlight to a row, so that row is the screen reader's focus: {shown:#}"
        );
    }
}

/// Fix 5 (a title that reads as an address is replaced by the host): titles that still
/// read as an address to a person, set by bob.test's page, as the tab's visible name and
/// accessible name. `looks_like_address` wants every label alphanumeric and an alphabetic
/// last label, and takes any whitespace as "not an address".
#[gpui::test]
fn r4_a_title_that_is_another_sites_address_is_replaced_by_the_host(cx: &mut TestAppContext) {
    let mut f = setup(cx, "r4");
    f.settle();
    f.cx.simulate_accessibility_activation();
    let ids = f.tab_ids();
    let (target, generation) = f.binding(ids[1]);
    // (title, what a person reads)
    let titles = [
        ("alice.test.", "a fully qualified host name"),
        ("192.168.1.1", "an IPv4 address"),
        ("localhost:8080", "a host and port"),
        ("alice\u{ad}.test", "alice.test with a soft hyphen (drawn as alice.test)"),
        ("alice.test\u{2800}", "alice.test with a blank braille cell"),
        ("https:/alice.test/login", "a web address with one slash"),
        ("https:\\\\alice.test", "a web address with backslashes"),
        ("alice\u{ff0e}test", "alice.test with a full-width dot"),
        ("alice.test | Sign in", "host, separator, words"),
        ("alice.test/login Secure", "address then a word"),
        ("\u{1f512} https alice.test", "padlock and address"),
    ];
    let mut rows = Vec::new();
    let mut posing = Vec::new();
    for (title, what) in titles {
        f.host_says(ids[1], json!({"event": "title", "target": target, "gen": generation, "title": title}));
        f.until(5.0, "title applied", |v, _| v.engine().tabs().iter().any(|t| t.title == title).then_some(()));
        f.pump();
        let tree = f.tree();
        let names: Vec<String> = nodes_with_role(&tree, "Tab")
            .iter()
            .filter(|n| n["aria"]["position_in_set"] == 2)
            .map(|n| n["aria"]["label"].as_str().unwrap_or("").to_owned())
            .collect();
        let name = names.first().cloned().unwrap_or_default();
        let replaced = name == "bob.test";
        rows.push(json!({"title": title, "reads_as": what, "tab_name": name, "replaced_by_host": replaced,
                         "looks_like_address": model::looks_like_address(&model::clean_title(title))}));
        // The strict cases: the whole title is an address of another site (no other word).
        let whole_address = !title.contains(' ');
        if whole_address && !replaced {
            posing.push(title);
        }
    }
    let shown = json!({"tab": "bob.test (https://bob.test/)", "titles": rows});
    recheck("r4_title_address_lookalikes", shown.clone());
    assert!(posing.is_empty(), "bob.test's tab is named by a title that is an address and nothing else: {posing:?}\n{shown:#}");
}

/// Fix 3 (paste hands the raw text to native-shell's rules): the window must do what
/// `omnibox::interpret` says for the pasted text, whatever cuts the address, and a
/// password never goes to the search provider for a cut that is not a typed space. Also
/// the cost of a very long paste.
#[gpui::test]
fn r5_paste_follows_the_rules_for_every_cut_and_survives_a_long_paste(cx: &mut TestAppContext) {
    let mut f = setup(cx, "r5");
    f.settle();
    let search = native_shell::Settings::default().search;
    let cuts = [
        ("lf", "\n"), ("cr", "\r"), ("crlf", "\r\n"), ("tab", "\t"), ("zwsp", "\u{200b}"), ("zwnj", "\u{200c}"),
        ("word_joiner", "\u{2060}"), ("bom", "\u{feff}"), ("rlo", "\u{202e}"), ("lrm", "\u{200e}"),
        ("line_separator", "\u{2028}"), ("paragraph_separator", "\u{2029}"), ("nel", "\u{85}"), ("nbsp", "\u{a0}"),
        ("soft_hyphen", "\u{ad}"), ("vertical_tab", "\u{b}"), ("form_feed", "\u{c}"), ("nul", "\0"),
        ("mongolian_vowel_separator", "\u{180e}"), ("hangul_filler", "\u{3164}"), ("isolate", "\u{2066}"),
        ("thin_space", "\u{2009}"), ("ideographic_space", "\u{3000}"),
    ];
    let mut rows = Vec::new();
    let mut leaks = Vec::new();
    let mut differs = Vec::new();
    for (name, cut) in cuts {
        let pasted = format!("https://alice:hunter2{cut}@bank.test/login");
        let core = native_shell::omnibox::interpret(&pasted, &search);
        f.cx.write_to_clipboard(gpui::ClipboardItem::new_string(pasted.clone()));
        f.keys(&format!("{CMD}-l"));
        f.keys(&format!("{CMD}-v"));
        let field = f.state()["address"].as_str().unwrap_or("").to_owned();
        f.keys("enter");
        let s = f.state();
        let outcome = s["ui"].as_array().unwrap().last().and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let refused = outcome.starts_with("refused Credentials");
        if field != pasted {
            differs.push(name);
        }
        if !refused && outcome.contains("hunter2") {
            leaks.push(name);
        }
        rows.push(json!({"cut": name, "core": format!("{core:?}").chars().take(60).collect::<String>(),
                         "field_is_raw_text": field == pasted, "window_did": outcome.chars().take(90).collect::<String>()}));
        f.keys("escape");
        f.settle();
    }
    // A long paste: one megabyte of text without a space, then one key.
    let long = "a".repeat(1 << 20);
    f.cx.write_to_clipboard(gpui::ClipboardItem::new_string(long.clone()));
    f.keys(&format!("{CMD}-l"));
    let began = Instant::now();
    f.keys(&format!("{CMD}-v"));
    let paste_ms = began.elapsed().as_millis() as u64;
    let began = Instant::now();
    f.keys("b");
    let key_ms = began.elapsed().as_millis() as u64;
    let len = f.state()["address"].as_str().map(str::len).unwrap_or(0);
    f.keys("escape");
    let shown = json!({"cuts": rows, "long_paste": {"bytes": long.len(), "field_bytes_after": len, "paste_ms": paste_ms, "next_key_ms": key_ms}});
    recheck("r5_paste_matrix", shown.clone());
    assert!(differs.is_empty(), "the field holds the pasted text as it is: {differs:?}\n{shown:#}");
    // A typed space equivalent (thin or ideographic space) is the rules' own choice; every
    // other cut must not send the password to the search provider.
    let leaks: Vec<&str> = leaks.into_iter().filter(|n| !["thin_space", "ideographic_space"].contains(n)).collect();
    assert!(leaks.is_empty(), "a password cut by an invisible or line character went to the search provider: {leaks:?}\n{shown:#}");
    assert!(key_ms < 1000, "one key after a 1 MiB paste takes under a second (debug build): {shown:#}");
}

/// Fixes 1, 2 and 4 against sequences: a pseudo-random walk over tab switches (key, click,
/// assistive technology), page navigations, the address field and Enter. After every
/// action, before any timer-driven refresh, and after every refresh:
/// - menu closed: the field shows the record of the visible tab;
/// - menu open: it belongs to the visible tab;
/// - the page area is covered by the window, or the compositor's scene is the visible
///   tab's and it is covered or shows the record's address.
#[gpui::test]
fn r6_the_bar_the_menu_and_the_page_stay_one_tab_through_random_actions(cx: &mut TestAppContext) {
    let mut f = setup(cx, "r6");
    f.settle();
    f.cx.simulate_accessibility_activation();
    let ids = f.tab_ids();
    let mut seed: u64 = 0x5eed_2026_1211;
    let mut next = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    let mut typed = false;
    let mut violations: Vec<Value> = Vec::new();
    let mut trail: Vec<String> = Vec::new();
    let mut navs = 0u64;
    let check = |f: &mut Fx, typed: bool, trail: &[String], when: &str, violations: &mut Vec<Value>| {
        let s = f.state();
        let (visible, record, selected, scene, committed) = f.view.update(f.cx, |v, _| {
            let e = v.engine();
            let r = e.compositor().last_report().cloned().unwrap_or_default();
            let committed = e.browser().visible().and_then(|t| e.browser().tab(t)).map(|t| t.nav.url().to_owned()).unwrap_or_default();
            (e.browser().visible().map(|t| t.0), e.address().map(|a| a.text), r.selected.map(|t| t.0), (r.address, r.covered), committed)
        });
        let record = record.unwrap_or_default();
        let mut bad = Vec::new();
        let menu_open = s["menu_open"] == true;
        if !menu_open && s["address"] != record.as_str() {
            bad.push("bar is not the record");
        }
        if menu_open && !typed && s["address"] != record.as_str() {
            bad.push("unedited open bar is not the record");
        }
        // An open menu with no tab at all is r7's subject; here only a wrong tab counts.
        if menu_open && s["menu_tab"].as_u64().is_some_and(|t| Some(t) != visible) {
            bad.push("menu belongs to another tab");
        }
        let window_cover = s["page_cover"] == true;
        if !window_cover && (selected != visible || !(scene.1 || scene.0 == committed)) {
            bad.push("page shown is not the visible tab's record");
        }
        let fresh = bad.iter().any(|b| !violations.iter().any(|v| v["what"].as_array().is_some_and(|w| w.iter().any(|x| x == b))));
        if fresh {
            violations.push(json!({"when": when, "what": bad, "bar": s["address"], "record": record, "committed": committed, "visible": visible,
                "menu_open": menu_open, "menu_tab": s["menu_tab"], "scene": {"tab": selected, "address": scene.0, "covered": scene.1},
                "last_actions": trail.iter().rev().take(6).rev().collect::<Vec<_>>()}));
        }
    };
    let steps = 400;
    for step in 0..steps {
        let action = match next(12) {
            0 | 1 => {
                f.keys_no_refresh("ctrl-tab");
                typed = false;
                "ctrl-tab".to_owned()
            }
            2 => {
                f.keys_no_refresh("ctrl-shift-tab");
                typed = false;
                "ctrl-shift-tab".to_owned()
            }
            3 => {
                let id = ids[next(4) as usize];
                let selector: &'static str = Box::leak(format!("tab-{id}").into_boxed_str());
                f.click_no_refresh(selector);
                typed = false;
                format!("click tab {id}")
            }
            4 => {
                // A page navigates itself: the visible tab or a background one.
                let id = ids[next(4) as usize];
                navs += 1;
                let url = format!("http://evil{navs}.test/");
                f.view.update(f.cx, |v, _| {
                    let _ = v.engine_mut().browser_mut().shell_mut().navigate(TabId(id), &url, native_shell::NavCause::Page);
                });
                format!("page of tab {id} navigates to {url}")
            }
            5 | 6 => {
                f.keys_no_refresh(&format!("{CMD}-l"));
                if f.state()["menu_open"] == false {
                    typed = false;
                }
                "address".to_owned()
            }
            7 => {
                if f.state()["focus"] == "address" {
                    f.keys_no_refresh("x");
                    typed = true;
                    "type x".to_owned()
                } else {
                    "(skip type)".to_owned()
                }
            }
            8 => {
                let focus = f.state()["focus"].clone();
                let bar = f.state()["address"].clone();
                let visible_before = f.view.update(f.cx, |v, _| v.engine().browser().visible().map(|t| t.0));
                f.keys_no_refresh("enter");
                typed = false;
                format!("enter (focus {focus}, bar {bar}, tab {visible_before:?})")
            }
            9 => {
                f.keys_no_refresh("escape");
                typed = false;
                "escape".to_owned()
            }
            10 => {
                f.keys_no_refresh("down");
                "down".to_owned()
            }
            _ => {
                let n = 1 + next(4);
                for _ in 0..n {
                    f.pump();
                }
                format!("{n} refreshes")
            }
        };
        trail.push(format!("{step}: {action}"));
        if f.state()["menu_open"] == false {
            typed = false;
        }
        check(&mut f, typed, &trail, "after the action, before a refresh", &mut violations);
        f.pump();
        check(&mut f, typed, &trail, "after one refresh", &mut violations);
    }
    let ui = f.state()["ui"].clone();
    let other_tab = ui.as_array().map(|a| a.iter().filter(|l| **l == "accept_refused_other_tab").count()).unwrap_or(0);
    let shown = json!({"steps": steps, "page_navigations": navs, "violations": violations, "accept_refused_other_tab": other_tab});
    recheck("r6_random_walk", shown.clone());
    assert!(shown["violations"].as_array().unwrap().is_empty(), "{shown:#}");
}

/// Fix 2's bookkeeping (`menu_tab`): a menu opened with Down in a focused field that
/// Ctrl-L did not open (after a tab switch closed the menu in place, or after Tab moved
/// focus into the field) belongs to no tab. `follow_record` then takes any change of the
/// record, a background tab's new title included, for a tab switch and closes the menu
/// under the user's hands; and Enter's "other tab" guard does not apply to it.
#[gpui::test]
fn r7_a_menu_opened_with_down_belongs_to_its_tab_and_stays_open(cx: &mut TestAppContext) {
    let mut f = setup(cx, "r7");
    f.settle();
    let ids = f.tab_ids();
    f.keys(&format!("{CMD}-l"));
    f.keys("ctrl-tab");
    f.settle();
    let focus = f.state()["focus"].clone();
    f.keys("down");
    f.keys("down");
    let open = f.state();
    // A background tab's page sets its title: nothing the user sees in the menu changes.
    let (target, generation) = f.binding(ids[3]);
    f.host_says(ids[3], json!({"event": "title", "target": target, "gen": generation, "title": "News"}));
    f.until(5.0, "title applied", |v, _| v.engine().tabs().iter().any(|t| t.title == "News").then_some(()));
    f.pump();
    let after = f.state();
    let closed_as_switch = after["ui"].as_array().is_some_and(|a| a.iter().any(|l| l == "menu_closed_tab_switch" ) && a.iter().rev().take(3).any(|l| l == "menu_closed_tab_switch"));
    let shown = json!({
        "focus_after_switch": focus,
        "after_down": {"menu_open": open["menu_open"], "menu_tab": open["menu_tab"], "menu_cursor": open["menu_cursor"], "rows": open["suggestions"]},
        "after_a_background_title": {"menu_open": after["menu_open"], "menu_cursor": after["menu_cursor"], "logged_menu_closed_tab_switch": closed_as_switch},
        "selected_tab_changed": open["tabs"].as_array().map(|t| t.iter().position(|x| x["selected"] == true)) != after["tabs"].as_array().map(|t| t.iter().position(|x| x["selected"] == true)),
    });
    recheck("r7_unbound_menu", shown.clone());
    assert_eq!(open["menu_open"], true, "Down opens the menu: {shown:#}");
    assert!(open["menu_tab"].is_u64(), "an open menu belongs to the visible tab: {shown:#}");
    assert_eq!(after["menu_open"], true, "the menu stays open while its tab is on screen: {shown:#}");
}

/// Fix 7 (idle): `Engine::busy` is true for as long as the visible tab is covered, and a
/// crash panel is a cover that stays until the user acts. A window showing one never goes
/// back to sleep: it refreshes every 8 ms for good.
#[gpui::test]
fn r8_a_window_showing_a_crash_panel_goes_idle(cx: &mut TestAppContext) {
    let mut f = setup(cx, "r8");
    f.settle();
    let lp = Loop::new(&mut f);
    let ids = f.tab_ids();
    f.view.update(f.cx, |v, _| {
        v.engine_mut().browser_mut().shell_mut().test_command(TabId(ids[0]), native_engine::Command::Test(json!({"exit": 3})));
    });
    f.until(5.0, "crash panel", |v, _| v.engine().tabs().first().is_some_and(|t| t.covered).then_some(()));
    let (ticks0, changes0, renders0) = f.view.update(f.cx, |v, _| (v.log.ticks, v.log.changes, v.log.renders));
    let began = Instant::now();
    let mut longest = Duration::ZERO;
    while began.elapsed() < Duration::from_secs(5) {
        longest = longest.max(lp.turn(&mut f).0);
    }
    let secs = began.elapsed().as_secs_f64();
    let (ticks1, changes1, renders1) = f.view.update(f.cx, |v, _| (v.log.ticks, v.log.changes, v.log.renders));
    let s = f.state();
    let shown = json!({
        "seconds_after_the_panel_appeared": (secs * 10.0).round() / 10.0, "refreshes_per_s": ((ticks1 - ticks0) as f64 / secs).round(),
        "changes": changes1 - changes0, "renders": renders1 - renders0, "longest_sleep_ms": longest.as_millis() as u64,
        "busy": s["busy"], "page_covered": s["compositor"]["covered"], "hosts_events": s["events"].as_array().map(|a| a.iter().take(1).cloned().collect::<Vec<_>>()),
    });
    recheck("r8_crash_panel_idle", shown.clone());
    assert!(longest >= IDLE_FALLBACK, "nothing changes on screen, so the window sleeps: {shown:#}");
}

/// On-screen run of 12 Dec 2026: a key held across Ctrl-Tab kept typing into the new tab. The
/// keyboard was on the GPUI page element for a moment, and its repeats went out as presses.
/// A repeat now goes only where its press went (the compositor's `unmatched_repeat`).
#[gpui::test]
fn a_repeat_through_the_page_element_goes_only_where_its_press_went(cx: &mut TestAppContext) {
    let mut f = setup(cx, "repeat");
    f.settle();
    let x = |f: &mut Fx, repeat: bool| {
        f.view.update(f.cx, |v, _| v.engine_mut().page_key(PageKey { code: 0x07_001B, modifiers: 0, text: "x".into(), repeat, up: false }))
    };
    assert_eq!(x(&mut f, true), Routed::Dropped("unmatched_repeat"), "a repeat with no press here");
    let press = x(&mut f, false);
    assert!(matches!(press, Routed::Page { .. }), "{press:?}");
    let repeat = x(&mut f, true);
    assert!(matches!(repeat, Routed::Page { .. }), "the repeat of a press made here: {repeat:?}");
}
