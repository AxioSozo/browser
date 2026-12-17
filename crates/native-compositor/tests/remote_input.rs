//! Remote-layer input and resize (contract §17a.1) over the fake host, headless: the
//! surface channel without buffers, input bound to the tab and document the window shows,
//! queued input routed against the tab it was aimed at, the size handshake, focus and
//! secure entry. Numbers are printed as `RLI {json}` lines.

mod support;

use std::time::{Duration, Instant};

use native_compositor::input::{Input, Route, Routed, Shortcut, MOD_CONTROL, MOD_META};
use native_compositor::scene::Geometry;
use native_engine::Command;
use native_shell::{NavCause, Panel, TabId};
use native_surface::wire::{Button, DeltaMode, Key, KeyKind, Phase, Pointer, PointerKind, PointerType, Wheel};
use serde_json::{json, Value};
use support::*;

fn key(code: u32, modifiers: u32, text: &str) -> Key {
    Key {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        timestamp_ns: 0,
        modifiers,
        code,
        native_code: 0,
        kind: KeyKind::Down,
        text: text.encode_utf16().collect(),
    }
}

fn pointer(x: i32, y: i32) -> Pointer {
    Pointer {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        timestamp_ns: 0,
        x_256: x * 256,
        y_256: y * 256,
        modifiers: 0,
        buttons: 1,
        pointer_id: 0,
        pressure: 0,
        kind: PointerKind::Down,
        button: Button::Left,
        pointer_type: PointerType::Mouse,
        click_count: 1,
    }
}

fn wheel(dy: i32) -> Wheel {
    Wheel {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        timestamp_ns: 0,
        x_256: 10 * 256,
        y_256: 10 * 256,
        dx_256: 0,
        dy_256: dy * 256,
        modifiers: 0,
        delta_mode: DeltaMode::Pixel,
        phase: Phase::None,
        momentum_phase: Phase::None,
        precise: true,
    }
}

const A: u32 = 0x07_0004;

/// A remote-layer fixture whose compositor says the remote layer works (the headless
/// backends have none; the scene carries the id and the rules are the same).
fn rfx() -> Fx {
    remote_fx(Ok(()), &[], None).0
}

/// Until `tab` is selected, shown uncovered over its layer, and input reaches it.
#[track_caller]
fn live(f: &mut Fx, tab: TabId) -> Route {
    f.until(|f| {
        let last = f.frames.last()?;
        let shown = last.report.selected == Some(tab) && !last.report.covered && last.report.remote.is_some();
        shown.then(|| f.c.route(&f.shell)).flatten()
    })
}

/// The inputs the host logged: (target, seq, gen, kind, verdict).
fn host_inputs(f: &Fx) -> Vec<(u64, u64, u64, String, String)> {
    f.log()
        .iter()
        .filter_map(|l| l.get("input"))
        .map(|i| {
            (
                i["target"].as_u64().unwrap(),
                i["seq"].as_u64().unwrap(),
                i["gen"].as_u64().unwrap(),
                i["kind"].as_str().unwrap().to_owned(),
                i["verdict"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn remote(f: &mut Fx, tab: TabId, value: Value) {
    f.shell.test_command(tab, Command::Test(json!({"remote": value})));
}

#[test]
fn input_reaches_the_shown_document_through_the_surface_channel() {
    let mut f = rfx();
    let tab = f.shell.open_tab(slot(), "https://alice.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    // Before the page shows: dropped by the shell, nothing reaches the host.
    f.step();
    assert!(matches!(f.c.key(&f.shell, key(A, 0, "a")), Routed::Dropped(_)));
    let route = live(&mut f, tab);
    assert_eq!(route.generation, 1);
    let target = f.target(tab);
    let mut sent = 0;
    for input in [Input::Key(key(A, 0, "a")), Input::Pointer(pointer(20, 30)), Input::Wheel(wheel(-40))] {
        match f.c.send_input(&f.shell, None, input) {
            Routed::Page { target: t, document_generation, .. } => {
                assert_eq!((t, document_generation), (target, 1));
                sent += 1;
            }
            other => panic!("{other:?}"),
        }
    }
    // Outside the content: never sent.
    assert_eq!(f.c.send_input(&f.shell, None, Input::Pointer(pointer(5000, 5))), Routed::Dropped("outside_content"));
    f.until(|f| (host_inputs(f).len() == sent).then_some(()));
    let inputs = host_inputs(&f);
    assert!(inputs.iter().all(|(t, _, g, _, v)| *t == target && *g == 1 && v == "Consumed"), "{inputs:?}");
    // A navigation: dropped from the commit until the new document shows, then generation 2.
    f.shell.navigate(tab, "https://bob.test/", NavCause::User).unwrap();
    f.until(|f| (f.tab(tab).nav.host_generation() == 2).then_some(()));
    f.step();
    assert!(matches!(f.c.key(&f.shell, key(A, 0, "b")), Routed::Dropped(_)));
    let route = live(&mut f, tab);
    assert_eq!(route.generation, 2);
    assert!(matches!(f.c.key(&f.shell, key(A, 0, "c")), Routed::Page { document_generation: 2, .. }));
    f.until(|f| (host_inputs(f).len() == sent + 1).then_some(()));
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
    eprintln!(
        "RLI {}",
        json!({"test": "delivery", "delivered": host_inputs(&f).len(), "consumed": host_inputs(&f).iter().filter(|i| i.4 == "Consumed").count()})
    );
}

#[test]
fn keys_meant_for_the_ui_never_reach_the_page() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    live(&mut f, tab);
    let command = if cfg!(target_os = "macos") { MOD_META } else { MOD_CONTROL };
    // Reserved shortcuts are the shell's, whatever has focus.
    assert_eq!(f.c.key(&f.shell, key(0x07_000F, command, "l")), Routed::Shell(Shortcut::FocusAddress));
    assert_eq!(f.c.key(&f.shell, key(0x07_002B, MOD_CONTROL, "")), Routed::Shell(Shortcut::NextTab));
    // The UI took focus (address bar, sidebar): keys and the input method are refused,
    // the pointer still reaches the page (a click there gives it focus back).
    f.c.set_page_focus(false);
    assert_eq!(f.c.key(&f.shell, key(A, 0, "a")), Routed::Dropped("page_not_focused"));
    assert!(matches!(f.c.send_input(&f.shell, None, Input::Pointer(pointer(1, 1))), Routed::Page { .. }));
    // The host is told: TARGET_CONFIG without `focused`.
    f.until(|f| {
        f.log().iter().rev().find_map(|l| l.get("remote_config").cloned()).filter(|c| c["flags"] == 1).map(|_| ())
    });
    f.c.set_page_focus(true);
    assert!(matches!(f.c.key(&f.shell, key(A, 0, "a")), Routed::Page { .. }));
    f.until(|f| {
        f.log().iter().rev().find_map(|l| l.get("remote_config").cloned()).filter(|c| c["flags"] == 3).map(|_| ())
    });
    f.until(|f| (host_inputs(f).len() == 2).then_some(()));
    let kinds: Vec<_> = host_inputs(&f).into_iter().map(|i| i.3).collect();
    assert_eq!(kinds, vec!["pointer", "key"]);
}

/// The M2.1 review's risk: keys queued while one tab was shown and routed after a switch.
/// Each event carries the route of the moment it arrived; it goes there or nowhere.
#[test]
fn queued_input_goes_only_where_it_was_aimed_across_tab_switches_and_commits() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    // Typed on A, then the user switches to B before the window routes them.
    let queued: Vec<(Route, Key)> = (0..5).map(|i| (route_a, key(A + i, 0, "x"))).collect();
    f.c.select(&mut f.shell, b);
    // Same refresh as the switch: nothing goes anywhere (the window still shows A, but
    // A is no longer the tab the user is on).
    assert_eq!(f.c.key(&f.shell, key(A, 0, "y")), Routed::Dropped("not_on_screen"));
    let route_b = live(&mut f, b);
    for (route, k) in queued {
        assert_eq!(f.c.send_input(&f.shell, Some(route), Input::Key(k)), Routed::Dropped("route_changed"));
    }
    assert!(matches!(f.c.send_input(&f.shell, Some(route_b), Input::Key(key(A, 0, "z"))), Routed::Page { .. }));

    // Random interleavings of typing, switching, navigating, refreshing and routing.
    let mut seed: u64 = 0x5eed_a11ce;
    let mut next = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    let mut queue: Vec<(Option<Route>, Key)> = Vec::new();
    let mut sent: Vec<(u64, u64, Route)> = Vec::new();
    let (mut delivered, mut dropped, mut switches, mut navigations) = (0, 0, 0, 0);
    let started = Instant::now();
    for i in 0..600 {
        match next(10) {
            0..=3 => queue.push((f.c.route(&f.shell), key(A + (i % 20) as u32, 0, "k"))),
            4 => {
                let other = if f.c.selected() == Some(a) { b } else { a };
                f.c.select(&mut f.shell, other);
                switches += 1;
            }
            5 if navigations < 6 => {
                let tab = f.c.selected().unwrap();
                let _ = f.shell.navigate(tab, &format!("https://carol{i}.test/"), NavCause::User);
                navigations += 1;
            }
            6 | 7 => {
                f.step();
                f.c.wait(Duration::from_millis(2));
            }
            _ => {
                for (route, k) in std::mem::take(&mut queue) {
                    let Some(route) = route else {
                        dropped += 1;
                        continue;
                    };
                    match f.c.send_input(&f.shell, Some(route), Input::Key(k)) {
                        Routed::Page { target, input_seq, document_generation } => {
                            assert_eq!((target, document_generation), (route.target, route.generation));
                            sent.push((target, input_seq, route));
                            delivered += 1;
                        }
                        Routed::Dropped(_) => dropped += 1,
                        Routed::Shell(_) => unreachable!(),
                    }
                }
            }
        }
    }
    // Everything the shell sent arrived, and only where it was aimed.
    f.until_for(10, |f| {
        let inputs = host_inputs(f);
        sent.iter().all(|(t, seq, _)| inputs.iter().any(|i| i.0 == *t && i.1 == *seq)).then_some(())
    });
    let inputs = host_inputs(&f);
    let mut wrong = 0;
    for (target, seq, route) in &sent {
        let at = inputs.iter().find(|i| i.0 == *target && i.1 == *seq).expect("sent input arrived");
        if at.0 != route.target || at.2 != route.generation {
            wrong += 1;
        }
    }
    // The rest are the releases the shell sent when a route changed (§17a.1 item 3): each to
    // a target and document that got key downs, never elsewhere.
    // (This test sends key downs only: every key with no text is such a release.)
    let mut pressed: std::collections::BTreeSet<(u64, u64)> =
        sent.iter().map(|(_, _, r)| (r.target, r.generation)).collect();
    pressed.insert((route_b.target, route_b.generation));
    let endings: Vec<(u64, u64)> = f
        .log()
        .iter()
        .filter_map(|l| l.get("input"))
        .filter(|i| i["kind"] == "key" && i["detail"] == "")
        .map(|i| (i["target"].as_u64().unwrap(), i["gen"].as_u64().unwrap()))
        .collect();
    wrong += endings.iter().filter(|e| !pressed.contains(e)).count();
    assert_eq!(wrong, 0, "{endings:?}");
    assert!(
        delivered > 20 && dropped > 0 && switches > 10,
        "delivered {delivered} dropped {dropped} switches {switches}"
    );
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
    eprintln!(
        "RLI {}",
        json!({"test": "switch_fuzz", "steps": 600, "switches": switches, "navigations": navigations,
               "delivered": delivered, "dropped": dropped, "endings": endings.len(), "wrong_tab_or_document": wrong,
               "ms": started.elapsed().as_millis() as u64})
    );
}

/// The size handshake (§17a.1 item 1): the layer is shown at the size the host confirmed,
/// clipped to the content, larger only one hold after the confirmation, never stretched.
#[test]
fn a_resized_page_is_shown_only_at_the_size_its_host_confirmed() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    live(&mut f, tab);
    let mut timings = Vec::new();
    for (delay, geometry) in [
        (120u64, Geometry { width: 480, height: 300, scale_120: 120 }),
        (0, Geometry { width: 520, height: 340, scale_120: 120 }),
        (60, Geometry { width: 300, height: 180, scale_120: 120 }),
        (0, Geometry { width: 640, height: 400, scale_120: 240 }),
    ] {
        remote(&mut f, tab, json!({"layer_delay_ms": delay}));
        f.run_for(Duration::from_millis(30));
        let content = geometry.content();
        let wanted = (content.width, content.height);
        let before = f.tab(tab).layer_size.map(|s| s.config_seq);
        let asked = Instant::now();
        f.c.resize(geometry);
        let mut answered: Option<Instant> = None;
        let mut shown_at: Option<Instant> = None;
        let end = Instant::now() + Duration::from_secs(5);
        while shown_at.is_none() || answered.is_none() {
            assert!(Instant::now() < end, "never shown at {wanted:?}: {:?}", f.frames.last());
            f.step();
            let last = f.frames.last().unwrap().report.clone();
            let size = last.remote_size.expect("remote layer in the scene");
            let confirmed = f.tab(tab).layer_size.expect("confirmed");
            // Never beyond what the host confirmed or the content rectangle.
            assert!(size.0 as f64 <= confirmed.width && size.1 as f64 <= confirmed.height, "{size:?} {confirmed:?}");
            assert!(size.0 <= content.width && size.1 <= content.height, "{size:?} over {content:?}");
            if answered.is_none()
                && Some(confirmed.config_seq) != before
                && (confirmed.width, confirmed.height) == (wanted.0 as f64, wanted.1 as f64)
            {
                answered = Some(confirmed.at);
            }
            if size == wanted && shown_at.is_none() {
                shown_at = Some(Instant::now());
                // A larger size shows only one hold after the host said so.
                if let Some(at) = answered {
                    let grew = wanted.0 > 320 || wanted.1 > 160;
                    if grew && answered.is_some() {
                        assert!(at.elapsed() >= Duration::from_millis(16), "grew {:?} after the answer", at.elapsed());
                    }
                }
            }
            f.c.wait(Duration::from_millis(2));
        }
        let answered = answered.expect("answered");
        timings.push(json!({"delay_ms": delay, "to": wanted, "answer_ms": (answered - asked).as_secs_f64() * 1000.0,
                            "shown_ms": (shown_at.unwrap() - asked).as_secs_f64() * 1000.0}));
        assert!(!f.c.resizing(&f.shell) || f.tab(tab).layer_size.is_some());
    }
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
    eprintln!("RLI {}", json!({"test": "resize", "steps": timings}));
}

#[test]
fn a_layer_config_the_shell_never_asked_for_ends_the_host_and_an_old_one_is_dropped() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    live(&mut f, tab);
    let target = f.target(tab);
    let confirmed = f.until(|f| f.tab(tab).layer_size);
    // An older answer changes nothing.
    f.raw(tab, json!({"event": "layer_config", "target": target, "config_seq": 1, "w": 10.0, "h": 10.0, "scale": 1.0}));
    f.run_for(Duration::from_millis(100));
    assert_eq!(f.tab(tab).layer_size.map(|s| s.config_seq), Some(confirmed.config_seq));
    // One for a config never sent: the host is at fault.
    f.raw(
        tab,
        json!({"event": "layer_config", "target": target, "config_seq": 9999, "w": 10.0, "h": 10.0, "scale": 1.0}),
    );
    f.until(|f| matches!(&f.tab(tab).panel, Some(Panel::HostFailed(r)) if r.contains("unknown_config")).then_some(()));
}

#[test]
fn secure_entry_follows_the_password_field_focus_and_the_app() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    let route = live(&mut f, tab);
    let target = f.target(tab);
    assert!(!f.c.secure_input_shown());
    remote(&mut f, tab, json!({"text_input": {"target": target, "gen": route.generation, "mode": "password"}}));
    f.until(|f| f.c.secure_input_shown().then_some(()));
    let mut flips = 1;
    f.c.set_page_focus(false);
    f.until(|f| (!f.c.secure_input_shown()).then_some(()));
    f.c.set_page_focus(true);
    f.until(|f| f.c.secure_input_shown().then_some(()));
    f.c.set_app_active(false);
    f.until(|f| (!f.c.secure_input_shown()).then_some(()));
    f.c.set_app_active(true);
    f.until(|f| f.c.secure_input_shown().then_some(()));
    flips += 4;
    // A password field of an older document is ignored; a commit turns it off.
    f.shell.navigate(tab, "https://bob.test/", NavCause::User).unwrap();
    f.until(|f| (!f.c.secure_input_shown()).then_some(()));
    let route = live(&mut f, tab);
    remote(&mut f, tab, json!({"text_input": {"target": target, "gen": 1, "mode": "password"}}));
    f.run_for(Duration::from_millis(150));
    assert!(!f.c.secure_input_shown());
    // A plain field turns it off again.
    remote(&mut f, tab, json!({"text_input": {"target": target, "gen": route.generation, "mode": "password"}}));
    f.until(|f| f.c.secure_input_shown().then_some(()));
    remote(&mut f, tab, json!({"text_input": {"target": target, "gen": route.generation, "mode": "text"}}));
    f.until(|f| (!f.c.secure_input_shown()).then_some(()));
    flips += 3;
    // A hidden tab's field never turns it on for the shown one.
    let other = f.open("https://carol.test/", false);
    remote(&mut f, tab, json!({"text_input": {"target": target, "gen": route.generation, "mode": "password"}}));
    f.until(|f| f.c.secure_input_shown().then_some(()));
    f.c.select(&mut f.shell, other);
    f.until(|f| (!f.c.secure_input_shown()).then_some(()));
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
    eprintln!("RLI {}", json!({"test": "secure_entry", "transitions_checked": flips + 2}));
}

#[test]
fn place_follows_the_content_rectangle_on_screen() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    live(&mut f, tab);
    f.c.place(100.0, 700.0, 1);
    f.run_for(Duration::from_millis(60));
    f.c.place(100.0, 700.0, 1);
    f.run_for(Duration::from_millis(60));
    f.c.place(140.0, 650.5, 2);
    f.run_for(Duration::from_millis(60));
    let places: Vec<Value> = f.commands().into_iter().filter(|c| c["cmd"] == "place").collect();
    assert_eq!(places.len(), 2, "{places:?}");
    assert_eq!(
        (places[1]["x"].as_f64(), places[1]["y"].as_f64(), places[1]["display"].as_u64()),
        (Some(140.0), Some(650.5), Some(2))
    );
}

// ---- Input that spans a route change, the size deadline (review M2.5, findings 1, 3-5) ----
// Each was a probe of docs/native/findings/m2-remote-layer-input-review.probes
// (review_remote_input.rs r1-r5) that failed on 2af44491d.

/// (target, kind, detail) of everything the host got.
fn host_details(f: &Fx) -> Vec<(u64, String, Value)> {
    f.log()
        .iter()
        .filter_map(|l| l.get("input"))
        .map(|i| (i["target"].as_u64().unwrap(), i["kind"].as_str().unwrap().to_owned(), i["detail"].clone()))
        .collect()
}

fn kinds_for(f: &Fx, target: u64) -> Vec<String> {
    host_details(f).into_iter().filter(|i| i.0 == target).map(|i| format!("{} {}", i.1, i.2)).collect()
}

fn key_kind(code: u32, kind: KeyKind, text: &str) -> Key {
    Key { kind, text: if kind == KeyKind::Up { vec![] } else { text.encode_utf16().collect() }, ..key(code, 0, text) }
}

fn pointer_kind(x: i32, y: i32, kind: PointerKind) -> Pointer {
    let pressed = matches!(kind, PointerKind::Down | PointerKind::Up);
    Pointer {
        kind,
        buttons: (kind == PointerKind::Down) as u16 | (kind == PointerKind::Move) as u16,
        button: if pressed { Button::Left } else { Button::None },
        click_count: pressed as u8,
        ..pointer(x, y)
    }
}

/// §17a.1 item 1 (fix round 2, recheck finding 2): a host that never answers a size
/// change. The shell does not refresh at the display rate while it waits (it sets a
/// deadline instead) and shows the last confirmed size cropped; every
/// `layer_config_timeout` it sends the config again, and only after `layer_config_fault`
/// (8 s) without an answer is that tab ended (`TabFault`). The host and its other tab go on.
#[test]
fn a_size_change_the_host_never_answers_ends_that_tab_only_after_seconds() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    let other = f.open("https://bob.test/", false);
    live(&mut f, tab);
    let before = f.until(|f| f.tab(tab).layer_size);
    let host = f.shell.supervisor().slot(&slot()).unwrap().host;
    remote(&mut f, tab, json!({"layer_delay_ms": null}));
    f.run_for(Duration::from_millis(50));
    let geometry = Geometry { width: 640, height: 400, scale_120: 120 };
    let wanted = (geometry.content().width, geometry.content().height);
    f.c.resize(geometry);
    let asked = Instant::now();
    let mut rows = vec![];
    for at in [500u64, 1300, 3000, 7500, 9000] {
        f.run_for(Duration::from_millis(at).saturating_sub(asked.elapsed()));
        rows.push(json!({"ms": at, "resizing": f.c.resizing(&f.shell), "deadline_set": f.c.deadline().is_some(),
                         "shown": f.frames.last().unwrap().report.remote_size, "wanted": wanted,
                         "resends": f.c.config_resends(), "panel": format!("{:?}", f.tab(tab).panel),
                         "other_tab_same_host": format!("{:?}", f.tab(other).panel),
                         "same_host": f.shell.supervisor().slot(&slot()).unwrap().host == host}));
    }
    eprintln!(
        "RLI {}",
        json!({"test": "resize_never_answered", "before": [before.width, before.height], "rows": rows})
    );
    // Waiting is not refreshing; the deadline is set while it waits.
    assert_eq!(rows[0]["resizing"], json!(false), "{rows:?}");
    assert_eq!(rows[0]["deadline_set"], json!(true), "{rows:?}");
    assert_eq!(
        rows[0]["shown"],
        json!([before.width as u32, before.height as u32]),
        "cropped at the confirmed size: {rows:?}"
    );
    for row in &rows[..4] {
        assert_eq!(row["panel"], json!("None"), "the tab was ended within 8 s: {rows:?}");
    }
    assert!(rows[1]["resends"].as_u64().unwrap() >= 1 && rows[3]["resends"].as_u64().unwrap() >= 6, "{rows:?}");
    let last = rows.last().unwrap();
    assert_eq!(last["panel"], json!("Some(TabFault(\"layer_config_timeout\"))"), "{rows:?}");
    assert_eq!(last["deadline_set"], json!(false), "{rows:?}");
    for row in &rows {
        assert_eq!(row["other_tab_same_host"], json!("None"), "{rows:?}");
        assert_eq!(row["same_host"], json!(true), "the host was ended: {rows:?}");
    }
    // The host's other tab is shown at once when its host answers again.
    remote(&mut f, other, json!({"layer_delay_ms": 0}));
    f.c.select(&mut f.shell, other);
    live(&mut f, other);
    f.until(|f| f.tab(other).layer_size.filter(|s| (s.width as u32, s.height as u32) == wanted));
}

/// §17a.1 item 1 (recheck n4): a live host that answers a size change after 1.2 s (its
/// heartbeat on time) keeps its tabs: the answer is shown when it comes.
#[test]
fn a_live_host_that_answers_a_size_change_late_keeps_its_tabs() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    live(&mut f, a);
    f.until(|f| f.tab(a).layer_size);
    let host = f.shell.supervisor().slot(&slot()).unwrap().host;
    remote(&mut f, a, json!({"layer_delay_ms": 1200}));
    f.run_for(Duration::from_millis(50));
    let geometry = Geometry { width: 640, height: 400, scale_120: 120 };
    let wanted = (geometry.content().width, geometry.content().height);
    f.c.resize(geometry);
    let asked = Instant::now();
    let shown = f.until(|f| f.tab(a).layer_size.filter(|s| (s.width as u32, s.height as u32) == wanted));
    let ms = asked.elapsed().as_millis() as u64;
    f.run_for(Duration::from_millis(3000));
    let row = json!({"answered_ms": ms, "size": [shown.width, shown.height], "tab_a": format!("{:?}", f.tab(a).panel),
                     "tab_b_hidden_same_host": format!("{:?}", f.tab(b).panel),
                     "same_host": f.shell.supervisor().slot(&slot()).unwrap().host == host, "resends": f.c.config_resends()});
    eprintln!("RLI {}", json!({"test": "late_size_answer", "row": row}));
    assert!(ms >= 1100, "{row}");
    assert_eq!(
        (row["tab_a"].clone(), row["tab_b_hidden_same_host"].clone(), row["same_host"].clone()),
        (json!("None"), json!("None"), json!(true)),
        "{row}"
    );
}

/// Finding 4 (I3): a key pressed while A was shown and released after the switch to B.
/// The release reaches A (the shell ends it there at the switch); B never gets a release
/// for a key it never saw go down.
#[test]
fn a_key_held_across_a_switch_is_released_on_its_own_tab_only() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    const P: u32 = 0x07_0013;
    assert!(matches!(
        f.c.send_input(&f.shell, Some(route_a), Input::Key(key_kind(P, KeyKind::Down, "p"))),
        Routed::Page { .. }
    ));
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    let up = f.c.send_input(&f.shell, Some(route_b), Input::Key(key_kind(P, KeyKind::Up, "")));
    // A key B did see go down still has its release.
    assert!(matches!(
        f.c.send_input(&f.shell, Some(route_b), Input::Key(key_kind(A, KeyKind::Down, "a"))),
        Routed::Page { .. }
    ));
    let up_b = f.c.send_input(&f.shell, Some(route_b), Input::Key(key_kind(A, KeyKind::Up, "")));
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RLI {}",
        json!({"test": "key_up_after_switch", "up_routed": format!("{up:?}"), "tab_a_got": to_a, "tab_b_got": to_b,
                               "ended": f.c.ended_inputs()})
    );
    assert_eq!(up, Routed::Dropped("unmatched_release"));
    assert!(matches!(up_b, Routed::Page { .. }));
    assert_eq!(to_a, vec!["key \"p\"", "key \"\""], "A gets its release");
    assert_eq!(to_b, vec!["key \"a\"", "key \"\""], "B gets only its own key");
}

/// Finding 5 (§11): a press in the page released outside it. AppKit sends the drag and the
/// release to the view the press began in; the page gets them, clamped to its rectangle
/// (implicit capture). A release with no press is dropped.
#[test]
fn a_press_in_the_page_released_outside_reaches_it_clamped() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    let route = live(&mut f, tab);
    let content = f.c.geometry().content();
    assert!(matches!(
        f.c.send_input(&f.shell, Some(route), Input::Pointer(pointer_kind(20, 30, PointerKind::Down))),
        Routed::Page { .. }
    ));
    let moved = f.c.send_input(&f.shell, Some(route), Input::Pointer(pointer_kind(-40, 30, PointerKind::Move)));
    let up = f.c.send_input(&f.shell, Some(route), Input::Pointer(pointer_kind(-40, 5000, PointerKind::Up)));
    // Capture ends with the release.
    let after = f.c.send_input(&f.shell, Some(route), Input::Pointer(pointer_kind(-40, 30, PointerKind::Move)));
    let stray = f.c.send_input(&f.shell, Some(route), Input::Pointer(pointer_kind(20, 30, PointerKind::Up)));
    f.run_for(Duration::from_millis(150));
    let got = kinds_for(&f, f.target(tab));
    eprintln!(
        "RLI {}",
        json!({"test": "release_outside", "move": format!("{moved:?}"), "up": format!("{up:?}"),
                               "after_release": format!("{after:?}"), "stray_up": format!("{stray:?}"), "host_got": got})
    );
    assert!(matches!(moved, Routed::Page { .. }) && matches!(up, Routed::Page { .. }), "{moved:?} {up:?}");
    let max_y = content.height as i32 * 256 - 1;
    assert_eq!(got, vec!["pointer [5120,7680]".to_owned(), "pointer [0,7680]".into(), format!("pointer [0,{max_y}]")]);
    assert_eq!(after, Routed::Dropped("outside_content"));
    assert_eq!(stray, Routed::Dropped("unmatched_release"));
    // A malformed event from the UI (a move that names a button: the review probe's) is
    // refused by the compositor, not sent to fail the host's channel.
    let bad = Pointer { kind: PointerKind::Move, ..pointer(20, 30) };
    assert_eq!(f.c.send_input(&f.shell, Some(route), Input::Pointer(bad)), Routed::Dropped("malformed_input"));
    f.run_for(Duration::from_millis(100));
    assert!(f.tab(tab).panel.is_none(), "{:?}", f.tab(tab).panel);
}

/// Finding 4/5: a button held across a switch is released on its own tab.
#[test]
fn a_button_held_across_a_switch_is_released_on_its_own_tab() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    f.c.send_input(&f.shell, Some(route_a), Input::Pointer(pointer_kind(20, 30, PointerKind::Down)));
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    let up = f.c.send_input(&f.shell, Some(route_b), Input::Pointer(pointer_kind(20, 30, PointerKind::Up)));
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RLI {}",
        json!({"test": "button_across_switch", "up": format!("{up:?}"), "tab_a_got": to_a, "tab_b_got": to_b})
    );
    assert_eq!(up, Routed::Dropped("unmatched_release"));
    assert_eq!(to_a, vec!["pointer [5120,7680]", "pointer [5120,7680]"], "press, then its release");
    assert!(to_b.is_empty(), "{to_b:?}");
}

/// Finding 1 (I3), the first review's r4 as written: a composition begun on A. At the
/// switch the shell finishes it on A (IME_FINISH: macOS keeps the marked text as typed when
/// a field loses focus). A commit of it that arrives after the switch stamped with B's route
/// (an input method that commits on `discardMarkedText`) is dropped (`composition_ended`):
/// B never gets it. The view stamps such steps with A's route besides (content.rs). A new
/// composition on B then goes to B.
#[test]
fn a_composition_begun_on_one_tab_ends_there_and_never_reaches_another() {
    use native_surface::wire::{ImeCommit, ImeSetComposition};
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    let set = Input::ImeSetComposition(ImeSetComposition {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        replacement: None,
        selection_start: 4,
        selection_end: 4,
        text: "niho".encode_utf16().collect(),
        underlines: Vec::new(),
    });
    assert!(matches!(f.c.send_input(&f.shell, Some(route_a), set), Routed::Page { .. }));
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    f.run_for(Duration::from_millis(100));
    let commit = Input::ImeCommit(ImeCommit {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        replacement: None,
        relative_cursor: 0,
        text: "nihon".encode_utf16().collect(),
    });
    let routed = f.c.send_input(&f.shell, Some(route_b), commit.clone());
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RLI {}",
        json!({"test": "composition_across_switch", "commit_routed": format!("{routed:?}"), "tab_a_got": to_a, "tab_b_got": to_b})
    );
    assert_eq!(routed, Routed::Dropped("composition_ended"));
    assert_eq!(to_a, vec!["ime_set \"niho\"", "ime_finish null"]);
    assert!(to_b.is_empty(), "{to_b:?}");
    // A late set-composition stamped for B is dropped too, until the user's new input: a
    // press the input method took (the view's word, kind 12). Then a new composition on B is
    // B's.
    let late_set = Input::ImeSetComposition(ImeSetComposition {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        replacement: None,
        selection_start: 5,
        selection_end: 5,
        text: "nihon".encode_utf16().collect(),
        underlines: Vec::new(),
    });
    assert_eq!(f.c.send_input(&f.shell, Some(route_b), late_set), Routed::Dropped("composition_ended"));
    f.c.note_new_input();
    let fresh = Input::ImeSetComposition(ImeSetComposition {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        replacement: None,
        selection_start: 2,
        selection_end: 2,
        text: "ka".encode_utf16().collect(),
        underlines: Vec::new(),
    });
    assert!(matches!(f.c.send_input(&f.shell, Some(route_b), fresh), Routed::Page { .. }));
    assert!(matches!(f.c.send_input(&f.shell, Some(route_b), commit), Routed::Page { .. }));
    f.run_for(Duration::from_millis(100));
    assert_eq!(kinds_for(&f, tb), vec!["ime_set \"ka\"", "ime_commit \"nihon\""]);
}

/// The keyboard leaves the page (the address bar takes focus): held keys and a composition
/// end on the page; a held button does not (the pointer still belongs to it).
#[test]
fn the_ui_taking_the_keyboard_ends_keys_on_the_page() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    let route = live(&mut f, tab);
    f.c.send_input(&f.shell, Some(route), Input::Key(key_kind(A, KeyKind::Down, "a")));
    f.c.send_input(&f.shell, Some(route), Input::Pointer(pointer_kind(20, 30, PointerKind::Down)));
    f.c.set_page_focus(false);
    let up = f.c.send_input(&f.shell, Some(route), Input::Key(key_kind(A, KeyKind::Up, "")));
    let release = f.c.send_input(&f.shell, Some(route), Input::Pointer(pointer_kind(20, 30, PointerKind::Up)));
    f.run_for(Duration::from_millis(150));
    let got = kinds_for(&f, f.target(tab));
    assert_eq!(up, Routed::Dropped("page_not_focused"));
    assert!(matches!(release, Routed::Page { .. }));
    assert_eq!(got, vec!["key \"a\"", "pointer [5120,7680]", "key \"\"", "pointer [5120,7680]"]);
}

/// Review r5, kept as a check: secure entry goes off when the host hangs, exits or stops
/// its heartbeat (it held on 2af44491d).
#[test]
fn secure_entry_goes_off_when_the_host_hangs_or_exits() {
    let mut rows = vec![];
    for how in ["hang", "exit", "stop_heartbeat"] {
        let mut f = rfx();
        let tab = f.open("https://alice.test/", true);
        let route = live(&mut f, tab);
        let target = f.target(tab);
        remote(&mut f, tab, json!({"text_input": {"target": target, "gen": route.generation, "mode": "password"}}));
        f.until(|f| f.c.secure_input_shown().then_some(()));
        let action = if how == "exit" { json!({"exit": 3}) } else { json!({how: true}) };
        f.shell.test_command(tab, Command::Test(action));
        let from = Instant::now();
        let mut off = None;
        while from.elapsed() < Duration::from_secs(20) {
            f.step();
            if !f.c.secure_input_shown() {
                off = Some(from.elapsed().as_millis() as u64);
                break;
            }
            f.c.wait(Duration::from_millis(4));
            f.shell.wait(Duration::from_millis(4));
        }
        rows.push(json!({"host": how, "secure_off_after_ms": off}));
    }
    eprintln!("RLI {}", json!({"test": "secure_entry_host_stops", "rows": rows}));
    for row in &rows {
        assert!(row["secure_off_after_ms"].as_u64().is_some_and(|ms| ms <= 6000), "{rows:?}");
    }
}

/// Recheck finding 1 (§17a.1 item 3): a key's auto-repeat is that key, held. Pressed on A,
/// its repeats after the switch to B (AppKit keeps sending them to the view, stamped with
/// B's route) are dropped (`unmatched_repeat`); B gets nothing. After a fresh press on B its
/// repeats are B's.
#[test]
fn the_repeat_of_a_key_held_across_a_switch_does_not_reach_the_other_tab() {
    const P: u32 = 0x07_0013;
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    assert!(matches!(
        f.c.send_input(&f.shell, Some(route_a), Input::Key(key_kind(P, KeyKind::Down, "p"))),
        Routed::Page { .. }
    ));
    assert!(matches!(
        f.c.send_input(&f.shell, Some(route_a), Input::Key(key_kind(P, KeyKind::Repeat, "p"))),
        Routed::Page { .. }
    ));
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    let repeats: Vec<Routed> = (0..3)
        .map(|_| f.c.send_input(&f.shell, Some(route_b), Input::Key(key_kind(P, KeyKind::Repeat, "p"))))
        .collect();
    let up = f.c.send_input(&f.shell, Some(route_b), Input::Key(key_kind(P, KeyKind::Up, "")));
    // A fresh press on B, then its own repeat.
    let fresh = [KeyKind::Down, KeyKind::Repeat, KeyKind::Up].map(|kind| {
        f.c.send_input(
            &f.shell,
            Some(route_b),
            Input::Key(key_kind(P, kind, if kind == KeyKind::Up { "" } else { "q" })),
        )
    });
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RLI {}",
        json!({"test": "key_repeat_after_switch", "repeats_after_switch": format!("{repeats:?}"), "up": format!("{up:?}"),
               "fresh_on_b": format!("{fresh:?}"), "tab_a_got": to_a, "tab_b_got": to_b})
    );
    assert!(repeats.iter().all(|r| *r == Routed::Dropped("unmatched_repeat")), "{repeats:?}");
    assert_eq!(to_a, vec!["key \"p\"", "key \"p\"", "key \"\""], "press, repeat, the shell's release");
    assert_eq!(to_b, vec!["key \"q\"", "key \"q\"", "key \"\""], "only the press made on B and its repeat");
}

/// Recheck finding 1b: the same when the document under a held key is replaced (the user
/// holds Return on a form that navigates): the new document gets none of its repeats.
#[test]
fn the_repeat_of_a_key_held_across_a_commit_does_not_reach_the_new_document() {
    const P: u32 = 0x07_0013;
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let route_1 = live(&mut f, a);
    assert!(matches!(
        f.c.send_input(&f.shell, Some(route_1), Input::Key(key_kind(P, KeyKind::Down, "p"))),
        Routed::Page { .. }
    ));
    f.shell.navigate(a, "https://alice.test/next", NavCause::User).unwrap();
    let route_2 = f.until(|f| f.c.route(&f.shell).filter(|r| r.generation != route_1.generation));
    let repeat = f.c.send_input(&f.shell, Some(route_2), Input::Key(key_kind(P, KeyKind::Repeat, "p")));
    let up = f.c.send_input(&f.shell, Some(route_2), Input::Key(key_kind(P, KeyKind::Up, "")));
    eprintln!(
        "RLI {}",
        json!({"test": "key_repeat_after_commit", "repeat": format!("{repeat:?}"), "up": format!("{up:?}")})
    );
    assert_eq!(repeat, Routed::Dropped("unmatched_repeat"));
    assert_eq!(up, Routed::Dropped("unmatched_release"));
}

/// Recheck finding 4 (§17a.1 item 3): a trackpad scroll begun on A is one input. At the
/// switch it is ended on A (a wheel event with phase Ended where it last was); the rest of
/// the gesture and its momentum arriving after the switch are dropped (`unmatched_scroll`).
/// A momentum that follows a gesture on the same tab goes on, and a mouse wheel's notches
/// (no phases) are inputs of their own.
#[test]
fn a_scroll_begun_on_one_tab_and_its_momentum_do_not_scroll_the_other() {
    let w = |dy: i32, phase: Phase, momentum_phase: Phase| Input::Wheel(Wheel { phase, momentum_phase, ..wheel(dy) });
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    for (phase, momentum) in [(Phase::Began, Phase::None), (Phase::Changed, Phase::None)] {
        assert!(matches!(f.c.send_input(&f.shell, Some(route_a), w(30, phase, momentum)), Routed::Page { .. }));
    }
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    let rest = f.c.send_input(&f.shell, Some(route_b), w(30, Phase::Changed, Phase::None));
    let lifted = f.c.send_input(&f.shell, Some(route_b), w(0, Phase::Ended, Phase::None));
    let momentum = f.c.send_input(&f.shell, Some(route_b), w(24, Phase::None, Phase::Changed));
    let notch = f.c.send_input(&f.shell, Some(route_b), w(40, Phase::None, Phase::None));
    // A whole gesture on B, with its momentum: B's.
    let on_b = [
        (Phase::Began, Phase::None),
        (Phase::Changed, Phase::None),
        (Phase::Ended, Phase::None),
        (Phase::None, Phase::Began),
        (Phase::None, Phase::Changed),
        (Phase::None, Phase::Ended),
    ]
    .map(|(phase, momentum)| f.c.send_input(&f.shell, Some(route_b), w(10, phase, momentum)));
    f.run_for(Duration::from_millis(150));
    let to_a: Vec<Value> =
        host_details(&f).into_iter().filter(|(t, k, _)| *t == ta && k == "wheel").map(|(_, _, d)| d).collect();
    let to_b = kinds_for(&f, tb);
    eprintln!(
        "RLI {}",
        json!({"test": "wheel_after_switch", "rest": format!("{rest:?}"), "lifted": format!("{lifted:?}"),
               "momentum": format!("{momentum:?}"), "notch": format!("{notch:?}"), "on_b": format!("{on_b:?}"),
               "ended_on_a": f.c.ended_inputs(), "tab_a_got": to_a, "tab_b_got": to_b})
    );
    for r in [rest, lifted, momentum] {
        assert_eq!(r, Routed::Dropped("unmatched_scroll"));
    }
    assert!(matches!(notch, Routed::Page { .. }));
    assert!(on_b.iter().all(|r| matches!(r, Routed::Page { .. })), "{on_b:?}");
    assert_eq!(to_a.len(), 3, "began, changed, the shell's end: {to_a:?}");
    assert_eq!(to_b.len(), 7, "the notch and B's own gesture: {to_b:?}");
}

/// Recheck finding 5 (§17a.1 item 3): a composition ended because the UI took the keyboard
/// (IME_FINISH on the page) is not continued when the page has the keyboard again: its late
/// commit is dropped (`composition_ended`); the view drops its marked text at the same time
/// (content_view.m `resignFirstResponder`).
#[test]
fn a_composition_ended_by_the_ui_taking_the_keyboard_is_not_continued() {
    use native_surface::wire::{ImeCommit, ImeSetComposition};
    let set = |text: &str| {
        Input::ImeSetComposition(ImeSetComposition {
            target: 0,
            input_seq: 0,
            document_generation: 0,
            replacement: None,
            selection_start: text.len() as u16,
            selection_end: text.len() as u16,
            text: text.encode_utf16().collect(),
            underlines: Vec::new(),
        })
    };
    let commit = Input::ImeCommit(ImeCommit {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        replacement: None,
        relative_cursor: 0,
        text: "nihon".encode_utf16().collect(),
    });
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let route_a = live(&mut f, a);
    let ta = f.target(a);
    assert!(matches!(f.c.send_input(&f.shell, Some(route_a), set("niho")), Routed::Page { .. }));
    f.c.set_page_focus(false);
    f.run_for(Duration::from_millis(80));
    let while_ui = f.c.send_input(&f.shell, Some(route_a), set("nihon"));
    f.c.set_page_focus(true);
    f.run_for(Duration::from_millis(80));
    let late = f.c.send_input(&f.shell, Some(route_a), commit.clone());
    // The next composition, after a press the input method took (the view's word), is new input.
    assert_eq!(f.c.send_input(&f.shell, Some(route_a), set("ka")), Routed::Dropped("composition_ended"));
    f.c.note_new_input();
    assert!(matches!(f.c.send_input(&f.shell, Some(route_a), set("ka")), Routed::Page { .. }));
    let next = f.c.send_input(&f.shell, Some(route_a), commit);
    f.run_for(Duration::from_millis(150));
    let to_a = kinds_for(&f, ta);
    eprintln!(
        "RLI {}",
        json!({"test": "composition_across_ui_focus", "while_ui": format!("{while_ui:?}"), "late_commit": format!("{late:?}"),
               "next_commit": format!("{next:?}"), "tab_a_got": to_a})
    );
    assert_eq!(while_ui, Routed::Dropped("page_not_focused"));
    assert_eq!(late, Routed::Dropped("composition_ended"));
    assert!(matches!(next, Routed::Page { .. }));
    assert_eq!(to_a, vec!["ime_set \"niho\"", "ime_finish null", "ime_set \"ka\"", "ime_commit \"nihon\""]);
}

/// Recheck 2 finding 3, the integration lead's decision (§17a.1 item 3): a trackpad gesture
/// whose beginning reached no page (it began while the tab's new document was not shown yet)
/// starts on the page that tab shows at its next event, momentum included; it never crosses
/// to another tab. A key pressed before the page was shown stays dropped whole: its repeats
/// never type into the page.
#[test]
fn a_gesture_begun_before_the_page_was_shown_starts_on_that_tabs_page_only() {
    const P: u32 = 0x07_0013;
    let w = |dy: i32, phase: Phase, momentum_phase: Phase| Input::Wheel(Wheel { phase, momentum_phase, ..wheel(dy) });
    let n = Phase::None;
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_1 = live(&mut f, a);
    let tb = f.target(b);
    f.shell.navigate(a, "https://alice.test/next", NavCause::User).unwrap();
    let (mut began, mut pressed) = (None, None);
    let route_2 = loop {
        f.step();
        match f.c.route(&f.shell) {
            Some(r) if r.generation != route_1.generation => break r,
            Some(_) => {}
            None if began.is_none() => {
                began = Some(f.c.send_input(&f.shell, None, w(10, Phase::Began, n)));
                pressed = Some(f.c.send_input(&f.shell, None, Input::Key(key_kind(P, KeyKind::Down, "p"))));
            }
            None => {}
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let rest: Vec<Routed> =
        (0..20).map(|_| f.c.send_input(&f.shell, Some(route_2), w(10, Phase::Changed, n))).collect();
    let lifted = f.c.send_input(&f.shell, Some(route_2), w(0, Phase::Ended, n));
    let momentum: Vec<Routed> =
        (0..10).map(|_| f.c.send_input(&f.shell, Some(route_2), w(8, n, Phase::Changed))).collect();
    let repeat = f.c.send_input(&f.shell, Some(route_2), Input::Key(key_kind(P, KeyKind::Repeat, "p")));
    let delivered = rest.iter().chain(&momentum).chain([&lifted]).filter(|r| matches!(r, Routed::Page { .. })).count();
    // The same on A again, then a switch to B before the next event: B gets nothing of it.
    f.shell.navigate(a, "https://alice.test/again", NavCause::User).unwrap();
    let mut began_again = None;
    while began_again.is_none() {
        f.step();
        if f.c.route(&f.shell).is_none() {
            began_again = Some(f.c.send_input(&f.shell, None, w(10, Phase::Began, n)));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    let on_b = f.c.send_input(&f.shell, Some(route_b), w(10, Phase::Changed, n));
    let momentum_on_b = f.c.send_input(&f.shell, Some(route_b), w(8, n, Phase::Changed));
    f.run_for(Duration::from_millis(100));
    eprintln!(
        "RLI {}",
        json!({"test": "gesture_began_before_shown", "began": format!("{began:?}"), "pressed": format!("{pressed:?}"),
               "delivered_of_31": delivered, "repeat": format!("{repeat:?}"), "began_again": format!("{began_again:?}"),
               "on_b": format!("{on_b:?}"), "momentum_on_b": format!("{momentum_on_b:?}"), "tab_b_got": kinds_for(&f, tb)})
    );
    assert!(matches!(began, Some(Routed::Dropped(_))), "{began:?}");
    assert!(matches!(pressed, Some(Routed::Dropped(_))), "{pressed:?}");
    assert_eq!(delivered, 31, "the gesture starts on the page shown on its tab: {rest:?} {lifted:?} {momentum:?}");
    assert_eq!(
        repeat,
        Routed::Dropped("unmatched_repeat"),
        "a press made before the page was shown never types into it"
    );
    assert_eq!((on_b, momentum_on_b), (Routed::Dropped("unmatched_scroll"), Routed::Dropped("unmatched_scroll")));
    assert!(kinds_for(&f, tb).is_empty());
}
