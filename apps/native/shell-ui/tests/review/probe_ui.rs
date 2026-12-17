//! Review probes for the GPUI window (M2.1). Each test states what must hold and fails on
//! the author's head 29c685847. They run on GPUI's test platform with the fake host:
//!
//!   cargo build -p native-engine --bin axio-fake-host      (repo root, same target dir)
//!   cargo test --features test-support --test review_ui -- --test-threads=1
//!
//! Each prints a `REVIEW {json}` line with what it saw.

#[path = "common.rs"]
mod common;

use std::time::{Duration, Instant};

use common::*;
use gpui::TestAppContext;
use serde_json::json;

/// I3 (BRIEF) and engine-surface-v2 §16: the address bar shows the committed origin of the
/// frame on screen. A tab switch changes the address in the same GPUI frame, but the
/// pixels only at the next engine refresh, which an idle window runs up to 250 ms later.
#[gpui::test]
fn p1_tab_switch_shows_the_new_address_over_the_old_tabs_pixels(cx: &mut TestAppContext) {
    let mut f = setup(cx, "p1");
    f.settle();
    let idle_delay = f.pump();
    let before = f.drawn();
    let ids = f.tab_ids();
    let selector: &'static str = Box::leak(format!("tab-{}", ids[1]).into_boxed_str());
    // The click, then everything GPUI does on its own (dispatch, render). No engine refresh:
    // in the real window the next one is `idle_delay` away.
    f.click_no_refresh(selector);
    let s = f.state();
    let after = f.drawn();
    let shown = json!({
        "idle_refresh_delay_ms": idle_delay.as_millis() as u64,
        "address_bar": s["address"],
        "compositor_scene": {"address": s["compositor"]["address"], "covered": s["compositor"]["covered"]},
        "page_image_before": {"txn": before.0, "pixel": before.1.map(|p| format!("{p:08x}"))},
        "page_image_after_click": {"txn": after.0, "pixel": after.1.map(|p| format!("{p:08x}"))},
    });
    report("p1_tab_switch", shown.clone());
    let bar_is_new = s["address"] == PAGES[1];
    let pixels_are_old = after == before && s["compositor"]["address"] == PAGES[0] && s["compositor"]["covered"] == false;
    assert!(
        !(bar_is_new && pixels_are_old),
        "the bar shows {} over the uncovered pixels of {} until the next refresh ({} ms when idle): {shown:#}",
        PAGES[1],
        PAGES[0],
        idle_delay.as_millis()
    );
}

/// I3: with the menu open the field stops following the record (`sync_address` returns
/// early). Ctrl-Tab while the address field has focus shows the next tab's page under the
/// previous tab's address, and Enter then loads that address in the wrong tab.
#[gpui::test]
fn p2_menu_open_then_next_tab_keeps_the_previous_tabs_address(cx: &mut TestAppContext) {
    let mut f = setup(cx, "p2");
    f.settle();
    f.keys(&format!("{CMD}-l"));
    assert_eq!(f.state()["focus"], "address");
    f.keys("ctrl-tab");
    f.until(10.0, "bob shown uncovered", |v, _| {
        let r = v.engine().compositor().last_report().cloned().unwrap_or_default();
        (r.address == PAGES[1] && !r.covered).then_some(())
    });
    let s = f.state();
    let shown = json!({
        "focus": s["focus"], "menu_open": s["menu_open"], "address_bar": s["address"],
        "record": s["address_view"]["text"],
        "page_on_screen": {"address": s["compositor"]["address"], "covered": s["compositor"]["covered"]},
        "selected_tab": s["tabs"].as_array().unwrap().iter().find(|t| t["selected"] == true).map(|t| t["id"].clone()),
    });
    report("p2_menu_open_tab_switch", shown.clone());
    // What Enter does now: the previous tab's address loads in the tab that is on screen.
    f.keys("enter");
    let ui = f.state()["ui"].clone();
    report("p2_enter_after_switch", json!({"ui": ui}));
    assert_eq!(s["address"], PAGES[1], "bar shows the address of the page on screen: {shown:#}");
}

/// I3: the same early return, driven by the page. The user opens the address field and
/// types nothing; the document navigates itself (a redirect, script, an opener). The new
/// origin paints under the old address, with the new document's security badge.
#[gpui::test]
fn p3_page_navigation_while_the_menu_is_open_leaves_the_old_address(cx: &mut TestAppContext) {
    let mut f = setup(cx, "p3");
    f.settle();
    let ids = f.tab_ids();
    f.keys(&format!("{CMD}-l"));
    // A navigation the user did not start (cause `page`).
    f.view.update(f.cx, |v, _| {
        v.engine_mut()
            .browser_mut()
            .shell_mut()
            .navigate(native_shell::TabId(ids[0]), "http://evil.test/", native_shell::NavCause::Page)
            .expect("navigate");
    });
    f.until(10.0, "evil.test shown uncovered", |v, _| {
        let r = v.engine().compositor().last_report().cloned().unwrap_or_default();
        (r.address == "http://evil.test/" && !r.covered).then_some(())
    });
    let s = f.state();
    let shown = json!({
        "user_typed": false, "menu_open": s["menu_open"], "address_bar": s["address"],
        "record": s["address_view"],
        "page_on_screen": {"address": s["compositor"]["address"], "covered": s["compositor"]["covered"]},
    });
    report("p3_page_navigation_menu_open", shown.clone());
    assert_eq!(s["address"], "http://evil.test/", "the unedited bar follows the commit on screen: {shown:#}");
}

/// UI spoofing: a page's title is shown as a suggestion row's main text and as the tab's
/// accessible name with no check. A title that is an address makes the row read as that
/// address; bidi and line controls pass through to the sidebar and the screen reader.
#[gpui::test]
fn p4_a_page_title_can_pose_as_an_address_in_the_menu_and_the_tab_list(cx: &mut TestAppContext) {
    let mut f = setup(cx, "p4");
    f.settle();
    let ids = f.tab_ids();
    let (target, generation) = f.binding(ids[1]);
    // bob.test's page calls itself alice's address, then adds a right-to-left override.
    f.host_says(ids[1], json!({"event": "title", "target": target, "gen": generation, "title": "https://alice.test/"}));
    f.until(5.0, "title applied", |v, _| v.engine().tabs().iter().any(|t| t.title == "https://alice.test/").then_some(()));
    f.cx.simulate_accessibility_activation();
    f.keys(&format!("{CMD}-l"));
    f.keys("a l i c e");
    let rows = f.view.update(f.cx, |v, _| v.suggestions().to_vec());
    let tree = f.tree();
    let options: Vec<String> =
        nodes_with_role(&tree, "ListBoxOption").iter().map(|n| n["aria"]["label"].as_str().unwrap_or("").to_owned()).collect();
    let posing: Vec<&native_shell::omnibox::Suggestion> =
        rows.iter().filter(|s| s.title.contains("://") && s.title != s.url).collect();
    f.keys("escape");
    f.host_says(ids[1], json!({"event": "title", "target": target, "gen": generation, "title": "Bank\u{202e}tset.ecila//:sptth\nSecure"}));
    f.until(5.0, "second title applied", |v, _| v.engine().tabs().iter().any(|t| t.title.starts_with("Bank")).then_some(()));
    // A title alone causes no render (p7); any other UI event does. Force one.
    f.view.update(f.cx, |_, cx| cx.notify());
    f.cx.run_until_parked();
    let tree = f.tree();
    let tab_names: Vec<String> =
        nodes_with_role(&tree, "Tab").iter().map(|n| n["aria"]["label"].as_str().unwrap_or("").to_owned()).collect();
    let controls: Vec<&String> = tab_names.iter().filter(|n| n.chars().any(|c| c.is_control() || ('\u{202a}'..='\u{202e}').contains(&c) || ('\u{2066}'..='\u{2069}').contains(&c))).collect();
    let shown = json!({
        "rows": rows.iter().map(|s| json!({"kind": format!("{:?}", s.kind), "main_text": if s.title.is_empty() { &s.url } else { &s.title }, "loads_or_switches_to": s.url})).collect::<Vec<_>>(),
        "screen_reader_options": options,
        "tab_names": tab_names,
    });
    report("p4_title_spoof", shown.clone());
    assert!(posing.is_empty(), "a row whose main text is an address other than its own: {shown:#}");
    assert!(controls.is_empty(), "bidi or control characters of a page title in a tab's name: {shown:#}");
}

/// T5 (idle CPU <= 0.3 %): an idle window still wakes four times a second, and every wake
/// recomposes the whole page in software and copies it (compose, read back, crop, compare)
/// although nothing changed.
#[gpui::test]
fn p5_an_idle_window_recomposes_the_page_on_every_wake(cx: &mut TestAppContext) {
    let mut f = setup(cx, "p5");
    f.settle();
    for _ in 0..20 {
        f.pump();
    }
    let delay = f.pump();
    let (txn0, renders0, image0) = f.view.update(f.cx, |v, _| {
        (v.engine().compositor().last_report().map(|r| r.txn).unwrap_or(0), v.log.renders, v.drawn_txn())
    });
    let n = 200u32;
    let began = Instant::now();
    f.view.update(f.cx, |v, _| {
        for _ in 0..n {
            v.engine_mut().tick();
        }
    });
    let per_tick = began.elapsed() / n;
    let (txn1, renders1, image1) = f.view.update(f.cx, |v, _| {
        (v.engine().compositor().last_report().map(|r| r.txn).unwrap_or(0), v.log.renders, v.drawn_txn())
    });
    let wakes_per_s = 1000.0 / delay.as_millis().max(1) as f64;
    let shown = json!({
        "idle_wake_every_ms": delay.as_millis() as u64,
        "scenes_composed_in_200_idle_refreshes": txn1 - txn0,
        "page_image_changed": image0 != image1, "renders": renders1 - renders0,
        "us_per_idle_refresh": per_tick.as_micros() as u64,
        "cpu_pct_from_refreshes_alone": (per_tick.as_secs_f64() * wakes_per_s * 100.0 * 1000.0).round() / 1000.0,
    });
    report("p5_idle_recompose", shown.clone());
    assert!(delay >= Duration::from_secs(1) || txn1 == txn0, "an idle refresh composes nothing new, or the window does not wake: {shown:#}");
}

/// Accessibility of the menu: the highlighted row must be what the screen reader hears.
/// The rows mark themselves `aria_active_descendant`, which GPUI honours only under a
/// focused ancestor; the list is a sibling of the address field, so the claim is dropped
/// and Down/Up change nothing a screen reader is told (the field's value stays the typed
/// text). A refused address is a `Status` row with no live announcement either.
#[gpui::test]
fn p6_the_highlighted_suggestion_is_not_announced(cx: &mut TestAppContext) {
    let mut f = setup(cx, "p6");
    f.settle();
    f.cx.simulate_accessibility_activation();
    f.keys(&format!("{CMD}-l"));
    f.keys("c a r o l");
    let before = f.tree();
    f.keys("down");
    let tree = f.tree();
    let options: Vec<_> = nodes_with_role(&tree, "ListBoxOption").iter().map(|n| n["aria"].clone()).collect();
    let combo: Vec<_> = nodes_with_role(&tree, "ComboBox").iter().map(|n| n["aria"].clone()).collect();
    let selected = options.iter().find(|o| o["selected"] == true).cloned();
    let shown = json!({
        "menu_cursor": f.state()["menu_cursor"],
        "focused_node_before_down": before["gpui_focus"], "focused_node_after_down": tree["gpui_focus"],
        "active_descendant_after_down": tree["active_descendant_focus"].as_str().map(|k| tree["nodes"][k]["aria"].clone()),
        "selected_option": selected, "combobox": combo,
    });
    report("p6_menu_a11y", shown.clone());
    assert!(selected.is_some(), "a row is selected: {shown:#}");
    // `active_descendant_focus` (like `gpui_focus`) is a key into `nodes` in GPUI 0.3.0's
    // debug tree, not the node itself: resolved here (fix round 1; the probe as written read
    // `null` whatever the window did).
    let active = tree["active_descendant_focus"].as_str().map(|k| tree["nodes"][k].clone()).unwrap_or_default();
    assert_eq!(
        active["aria"]["label"], selected.unwrap()["label"],
        "the highlighted row is the screen reader's focus (or the field's value changes with it): {shown:#}"
    );
}

/// I3 / security indicator: the window re-renders only on a `ShellEvent`. The record also
/// changes without one: a `security` event (the document loaded insecure content: the
/// record goes to not secure) and a `title` event. The badge keeps saying "Secure
/// connection", and the tab keeps its old name, until some unrelated event draws again.
#[gpui::test]
fn p7_a_lost_secure_state_and_a_new_title_never_reach_the_window(cx: &mut TestAppContext) {
    let mut f = setup(cx, "p7");
    f.settle();
    f.cx.simulate_accessibility_activation();
    f.pump();
    let ids = f.tab_ids();
    let (target, generation) = f.binding(ids[0]);
    let badge = |tree: &serde_json::Value| -> Vec<String> {
        nodes_with_role(tree, "Image").iter().map(|n| n["aria"]["label"].as_str().unwrap_or("").to_owned()).collect()
    };
    let names = |tree: &serde_json::Value| -> Vec<String> {
        let mut v: Vec<(u64, String)> = nodes_with_role(tree, "Tab")
            .iter()
            .map(|n| (n["aria"]["position_in_set"].as_u64().unwrap_or(0), n["aria"]["label"].as_str().unwrap_or("").to_owned()))
            .collect();
        v.sort();
        v.into_iter().map(|(_, n)| n).collect()
    };
    let before = f.tree();
    let renders0 = f.view.update(f.cx, |v, _| v.log.renders);
    f.host_says(ids[0], json!({"event": "security", "target": target, "gen": generation, "secure_content": false}));
    f.host_says(ids[0], json!({"event": "title", "target": target, "gen": generation, "title": "Inbox (1)"}));
    f.until(5.0, "record changed", |v, _| {
        let a = v.engine().address()?;
        let titled = v.engine().tabs().first().is_some_and(|t| t.title == "Inbox (1)");
        (a.security == native_shell::omnibox::Security::NotSecure && titled).then_some(())
    });
    // Two seconds of the window's own refreshes at its idle rate.
    for _ in 0..8 {
        f.pump();
    }
    let after = f.tree();
    let renders1 = f.view.update(f.cx, |v, _| v.log.renders);
    let record = f.view.update(f.cx, |v, _| format!("{:?}", v.engine().address().unwrap().security));
    let shown = json!({
        "record_security": record, "badge_before": badge(&before), "badge_after": badge(&after),
        "record_title": "Inbox (1)", "tab_names_before": names(&before), "tab_names_after": names(&after),
        "renders_since_the_events": renders1 - renders0,
    });
    report("p7_stale_badge_and_title", shown.clone());
    assert_eq!(badge(&after), vec!["Not secure".to_owned()], "the badge follows the record: {shown:#}");
    assert_eq!(names(&after)[0], "Inbox (1)", "the tab's name follows the record: {shown:#}");
}

/// The omnibox must apply native-shell's typed-input rules to what the user gave it. Paste
/// rewrites the text first (`text.replace("\n", " ")` in text_input.rs), so an address with
/// a password that wraps over two lines, which `omnibox::interpret` refuses ("an address cut
/// by a tab, newline or zero-width character counts too"), reaches the rules as two words
/// and is sent to the search provider, password included.
/// Second observation: the field binds copy, cut, paste and select-all to `cmd-` on every
/// platform, so on Linux Ctrl-V does nothing in the address field.
#[gpui::test]
fn p8_a_pasted_wrapped_address_with_a_password_goes_to_the_search_provider(cx: &mut TestAppContext) {
    let mut f = setup(cx, "p8");
    f.settle();
    let pasted = "https://alice:hunter2\n@bank.test/login";
    let search = native_shell::Settings::default().search;
    let core = native_shell::omnibox::interpret(pasted, &search);
    f.cx.write_to_clipboard(gpui::ClipboardItem::new_string(pasted.to_owned()));
    f.keys(&format!("{CMD}-l"));
    // The platform's own paste key first (Ctrl-V on Linux, Cmd-V on macOS).
    f.keys(&format!("{CMD}-v"));
    let after_platform_paste = f.state()["address"].clone();
    f.keys("cmd-v");
    let field = f.state()["address"].clone();
    f.keys("enter");
    let s = f.state();
    let outcome = s["ui"].as_array().unwrap().last().cloned().unwrap_or_default();
    let shown = json!({
        "clipboard": pasted, "core_interpret": format!("{core:?}"),
        "field_after_platform_paste_key": after_platform_paste, "field_after_cmd_v": field,
        "window_did": outcome, "pending": s["address_view"]["pending"], "menu_open": s["menu_open"],
    });
    report("p8_paste", shown.clone());
    assert!(
        outcome.as_str().unwrap_or("").starts_with("refused Credentials"),
        "the window does what omnibox::interpret says for the pasted text ({core:?}): {shown:#}"
    );
}
