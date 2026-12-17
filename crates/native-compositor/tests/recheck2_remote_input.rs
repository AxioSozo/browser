//! Recheck 2 of m2-remote-layer-input (fix round 2, 2fdae458b), fake host, headless.
//! Copied into crates/native-compositor/tests/ by run_fake.sh. `n*` are findings (they fail
//! while the finding stands), `c*` are checks that are expected to pass. Lines: `RC2 {json}`.

// Kept as a test (fix round 3), the reviewer's file unchanged but for this line: one
// helper is not used by its tests.
#![allow(dead_code)]

mod support;

use std::time::{Duration, Instant};

use native_compositor::input::{Input, Route, Routed, MOD_CONTROL, MOD_META};

/// The platform's command modifier, as `input::command` reads it: Cmd on macOS, Ctrl elsewhere.
const CMD: u32 = if cfg!(target_os = "macos") { MOD_META } else { MOD_CONTROL };
use native_compositor::scene::Geometry;
use native_engine::Command;
use native_shell::{NavCause, TabId};
use native_surface::wire::{
    Button, DeltaMode, ImeCommit, ImeSetComposition, Key, KeyKind, Phase, Pointer, PointerKind, PointerType, Wheel,
};
use serde_json::{json, Value};
use support::*;

const P: u32 = 0x07_0013;
const Q: u32 = 0x07_0014 + 0x10; // any other key
const R: u32 = 0x07_0015;

fn key(code: u32, modifiers: u32, kind: KeyKind, text: &str) -> Input {
    Input::Key(Key {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        timestamp_ns: 0,
        modifiers,
        code,
        native_code: 0,
        kind,
        text: if kind == KeyKind::Up { vec![] } else { text.encode_utf16().collect() },
    })
}

fn pointer_down(x: i32, y: i32) -> Input {
    Input::Pointer(Pointer {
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
    })
}

fn wheel(dy: i32, phase: Phase, momentum_phase: Phase) -> Input {
    Input::Wheel(Wheel {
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
        phase,
        momentum_phase,
        precise: true,
    })
}

fn set(text: &str) -> Input {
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
}

fn commit(text: &str) -> Input {
    Input::ImeCommit(ImeCommit {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        replacement: None,
        relative_cursor: 0,
        text: text.encode_utf16().collect(),
    })
}

fn rfx() -> Fx {
    remote_fx(Ok(()), &[], None).0
}

#[track_caller]
fn live(f: &mut Fx, tab: TabId) -> Route {
    f.until(|f| {
        let last = f.frames.last()?;
        let shown = last.report.selected == Some(tab) && !last.report.covered && last.report.remote.is_some();
        shown.then(|| f.c.route(&f.shell)).flatten()
    })
}

fn kinds_for(f: &Fx, target: u64) -> Vec<String> {
    f.log()
        .iter()
        .filter_map(|l| l.get("input"))
        .filter(|i| i["target"].as_u64() == Some(target))
        .map(|i| format!("{} {}", i["kind"].as_str().unwrap(), i["detail"]))
        .collect()
}

fn answers_for(f: &Fx, target: u64) -> usize {
    f.log().iter().filter_map(|l| l.get("layer_config")).filter(|c| c["target"].as_u64() == Some(target)).count()
}

fn remote(f: &mut Fx, tab: TabId, value: Value) {
    f.shell.test_command(tab, Command::Test(json!({"remote": value})));
}

/// One steady drag of the window edge: the size changes every `every`-th refresh (16 ms
/// apart) for `secs`, with a host that answers every size change `delay` ms after it got it.
/// Returns (when the tab got a panel, the panel, size changes sent, answers the host gave).
fn drag(every: u32, delay: u64, secs: f64) -> (Option<f64>, String, u32, usize, String) {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    let other = f.open("https://bob.test/", false);
    live(&mut f, tab);
    f.until(|f| f.tab(tab).layer_size);
    remote(&mut f, tab, json!({"layer_delay_ms": delay}));
    f.run_for(Duration::from_millis(50));
    let target = f.target(tab);
    let before = answers_for(&f, target);
    let started = Instant::now();
    let (mut n, mut sent, mut fault) = (0u32, 0u32, None);
    while started.elapsed().as_secs_f64() < secs {
        if n % every == 0 {
            // The edge moves a pixel per size change, back and forth over 200 px.
            let k = sent % 400;
            let w = 480 + if k < 200 { k } else { 400 - k };
            f.c.resize(Geometry { width: w, height: 300, scale_120: 120 });
            sent += 1;
        }
        f.step();
        n += 1;
        if f.tab(tab).panel.is_some() {
            fault = Some(started.elapsed().as_secs_f64());
            break;
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    f.run_for(Duration::from_millis(100));
    let answers = answers_for(&f, target) - before;
    (fault, format!("{:?}", f.tab(tab).panel), sent, answers, format!("{:?}", f.tab(other).panel))
}

/// FINDING 1. The size wait is no longer restarted by an answer or a newer size
/// (`SizeWait.since`: "a resend or a newer size does not restart it"), and it is cleared only
/// by a refresh that finds the newest config answered. While the size changes every refresh
/// (a window edge dragged steadily), the newest config is never the answered one at that
/// moment, although the host answers every one of them. After 8 s the tab is ended.
#[test]
fn r_recheck2_n1_a_steady_window_drag_ends_the_tab_of_a_host_that_answers_every_size() {
    let mut rows = vec![];
    for (every, delay, secs) in [(1u32, 0u64, 10.0), (1, 30, 10.0), (2, 0, 10.0), (3, 30, 10.0)] {
        let (fault, panel, sent, answers, other) = drag(every, delay, secs);
        rows.push(json!({"size_change_every_refreshes": every, "host_answers_after_ms": delay, "sizes_sent": sent,
                         "answers_from_host": answers, "tab_ended_after_s": fault, "panel": panel, "other_tab": other}));
    }
    eprintln!("RC2 {}", json!({"test": "steady_drag", "rows": rows}));
    for row in &rows {
        assert_eq!(
            row["panel"],
            json!("None"),
            "a host that answered {} size changes lost its tab: {rows:#?}",
            row["answers_from_host"]
        );
    }
}

/// FINDING 1, second shape: the host answers the first size late and is still on a newer one
/// when the 8 s are over: progress (an answer arrived) does not restart the wait either.
#[test]
fn r_recheck2_n1b_an_answer_that_arrives_does_not_restart_the_wait() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    live(&mut f, tab);
    f.until(|f| f.tab(tab).layer_size);
    let target = f.target(tab);
    // Every size change is answered 1.5 s after it arrived; a new size every 2 s.
    remote(&mut f, tab, json!({"layer_delay_ms": 1500}));
    f.run_for(Duration::from_millis(50));
    let before = answers_for(&f, target);
    let started = Instant::now();
    let mut rows = vec![];
    for i in 0..6u32 {
        f.c.resize(Geometry { width: 500 + 20 * i, height: 320, scale_120: 120 });
        f.run_for(Duration::from_millis(1900));
        rows.push(json!({"s": started.elapsed().as_secs_f64(), "confirmed": f.tab(tab).layer_size.map(|s| s.width),
                         "answers": answers_for(&f, target) - before, "panel": format!("{:?}", f.tab(tab).panel)}));
        if f.tab(tab).panel.is_some() {
            break;
        }
    }
    eprintln!("RC2 {}", json!({"test": "progress_does_not_restart", "rows": rows}));
    assert_eq!(rows.last().unwrap()["panel"], json!("None"), "{rows:#?}");
}

/// FINDING 3, the compositor's half. §17a.1: "The compositor holds the same line for a step
/// that reaches it anyway". It holds it for IME_COMMIT, IME_FINISH and IME_CANCEL only: a
/// late IME_SET_COMPOSITION (the commonest late step: the input method updates the marked
/// text, then commits) is delivered to B and opens the door for the commit that follows.
#[test]
fn r_recheck2_n3_a_late_set_composition_reaches_the_new_tab_and_lets_the_commit_through() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    assert!(matches!(f.c.send_input(&f.shell, Some(route_a), set("niho")), Routed::Page { .. }));
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    f.run_for(Duration::from_millis(100));
    let late_set = f.c.send_input(&f.shell, Some(route_b), set("nihon"));
    let late_commit = f.c.send_input(&f.shell, Some(route_b), commit("nihon"));
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RC2 {}",
        json!({"test": "late_set_then_commit", "late_set": format!("{late_set:?}"), "late_commit": format!("{late_commit:?}"),
               "tab_a_got": to_a, "tab_b_got": to_b})
    );
    assert!(to_b.is_empty(), "B got the composition begun on A: {to_b:?}");
}

/// FINDING 3, the time bound: r4 exactly as the first review wrote it, with the commit 1.1 s
/// after the switch instead of 0.1 s (a candidate window that stayed open, a slow input
/// method). Nothing but the clock tells this commit from the one r4 sends.
#[test]
fn r_recheck2_n3b_r4_with_the_commit_one_second_later() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    assert!(matches!(f.c.send_input(&f.shell, Some(route_a), set("niho")), Routed::Page { .. }));
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    f.run_for(Duration::from_millis(1100));
    let routed = f.c.send_input(&f.shell, Some(route_b), commit("nihon"));
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RC2 {}",
        json!({"test": "r4_plus_1s", "commit_routed": format!("{routed:?}"), "tab_a_got": to_a, "tab_b_got": to_b})
    );
    assert!(to_b.is_empty(), "B got the commit of A's composition: {to_b:?}");
}

/// CHECK (fix 1): a key held while the UI takes the keyboard (Cmd-L) and gives it back.
#[test]
fn r_recheck2_c1_a_key_held_across_the_ui_taking_the_keyboard() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let route = live(&mut f, a);
    let ta = f.target(a);
    assert!(matches!(f.c.send_input(&f.shell, Some(route), key(P, 0, KeyKind::Down, "p")), Routed::Page { .. }));
    f.c.set_page_focus(false);
    let while_ui = f.c.send_input(&f.shell, Some(route), key(P, 0, KeyKind::Repeat, "p"));
    f.c.set_page_focus(true);
    f.run_for(Duration::from_millis(50));
    let back = f.c.send_input(&f.shell, Some(route), key(P, 0, KeyKind::Repeat, "p"));
    let up = f.c.send_input(&f.shell, Some(route), key(P, 0, KeyKind::Up, ""));
    let fresh =
        [KeyKind::Down, KeyKind::Repeat, KeyKind::Up].map(|k| f.c.send_input(&f.shell, Some(route), key(P, 0, k, "p")));
    f.run_for(Duration::from_millis(150));
    let got = kinds_for(&f, ta);
    eprintln!(
        "RC2 {}",
        json!({"test": "repeat_across_ui_focus", "while_ui": format!("{while_ui:?}"), "back": format!("{back:?}"),
                               "up": format!("{up:?}"), "fresh": format!("{fresh:?}"), "page_got": got})
    );
    assert_eq!(while_ui, Routed::Dropped("page_not_focused"));
    assert_eq!(back, Routed::Dropped("unmatched_repeat"));
    assert_eq!(up, Routed::Dropped("unmatched_release"));
    assert!(fresh.iter().all(|r| matches!(r, Routed::Page { .. })));
    assert_eq!(got.len(), 5, "press, the shell's release, then press, repeat, release: {got:?}");
}

/// CHECK (fix 1): a key held while its tab is hidden and shown again (A, B, A), and a key
/// whose press went to the UI (the page had no keyboard focus, or it was a shell shortcut).
#[test]
fn r_recheck2_c2_a_key_held_across_a_hidden_tab_and_a_key_pressed_in_the_ui() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    assert!(matches!(f.c.send_input(&f.shell, Some(route_a), key(P, 0, KeyKind::Down, "p")), Routed::Page { .. }));
    f.c.select(&mut f.shell, b);
    live(&mut f, b);
    f.c.select(&mut f.shell, a);
    let again = live(&mut f, a);
    let same_route = again == route_a;
    let repeat = f.c.send_input(&f.shell, Some(again), key(P, 0, KeyKind::Repeat, "p"));
    let up = f.c.send_input(&f.shell, Some(again), key(P, 0, KeyKind::Up, ""));
    // A press that went to the UI: the page had no focus (Return in the address bar).
    f.c.set_page_focus(false);
    let ui_down = f.c.send_input(&f.shell, Some(again), key(Q, 0, KeyKind::Down, "q"));
    f.c.set_page_focus(true);
    let ui_repeat = f.c.send_input(&f.shell, Some(again), key(Q, 0, KeyKind::Repeat, "q"));
    // A shell shortcut (Cmd-R; Ctrl-R off macOS) and, after the modifier is released, the
    // repeat of R alone.
    let shortcut = f.c.send_input(&f.shell, Some(again), key(R, CMD, KeyKind::Down, "r"));
    let bare_repeat = f.c.send_input(&f.shell, Some(again), key(R, 0, KeyKind::Repeat, "r"));
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RC2 {}",
        json!({"test": "repeat_hidden_and_ui", "same_route": same_route, "repeat": format!("{repeat:?}"),
        "up": format!("{up:?}"), "ui_down": format!("{ui_down:?}"), "ui_repeat": format!("{ui_repeat:?}"),
        "shortcut": format!("{shortcut:?}"), "bare_repeat": format!("{bare_repeat:?}"), "tab_a_got": to_a, "tab_b_got": to_b})
    );
    assert_eq!(repeat, Routed::Dropped("unmatched_repeat"));
    assert_eq!(up, Routed::Dropped("unmatched_release"));
    assert_eq!(ui_down, Routed::Dropped("page_not_focused"));
    assert_eq!(ui_repeat, Routed::Dropped("unmatched_repeat"));
    assert!(matches!(shortcut, Routed::Shell(_)));
    assert_eq!(bare_repeat, Routed::Dropped("unmatched_repeat"));
    assert_eq!(to_a.len(), 2, "press and the shell's release: {to_a:?}");
    assert!(to_b.is_empty(), "{to_b:?}");
}

/// CHECK (fix 1): two keys held, one released; then a switch.
#[test]
fn r_recheck2_c3_two_keys_held_and_one_released() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    for (code, text) in [(P, "p"), (Q, "q")] {
        assert!(matches!(
            f.c.send_input(&f.shell, Some(route_a), key(code, 0, KeyKind::Down, text)),
            Routed::Page { .. }
        ));
    }
    let up_p = f.c.send_input(&f.shell, Some(route_a), key(P, 0, KeyKind::Up, ""));
    let repeat_p = f.c.send_input(&f.shell, Some(route_a), key(P, 0, KeyKind::Repeat, "p"));
    let repeat_q = f.c.send_input(&f.shell, Some(route_a), key(Q, 0, KeyKind::Repeat, "q"));
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    let q_on_b = f.c.send_input(&f.shell, Some(route_b), key(Q, 0, KeyKind::Repeat, "q"));
    // A fresh press of P on B while Q is still held from A: P and its repeat are B's, Q's are not.
    let p_on_b = [KeyKind::Down, KeyKind::Repeat].map(|k| f.c.send_input(&f.shell, Some(route_b), key(P, 0, k, "p")));
    let q_again = f.c.send_input(&f.shell, Some(route_b), key(Q, 0, KeyKind::Repeat, "q"));
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RC2 {}",
        json!({"test": "two_keys", "up_p": format!("{up_p:?}"), "repeat_p": format!("{repeat_p:?}"),
        "repeat_q": format!("{repeat_q:?}"), "q_on_b": format!("{q_on_b:?}"), "p_on_b": format!("{p_on_b:?}"),
        "q_again": format!("{q_again:?}"), "tab_a_got": to_a, "tab_b_got": to_b})
    );
    assert!(matches!(up_p, Routed::Page { .. }));
    assert_eq!(repeat_p, Routed::Dropped("unmatched_repeat"));
    assert!(matches!(repeat_q, Routed::Page { .. }));
    assert_eq!(q_on_b, Routed::Dropped("unmatched_repeat"));
    assert!(p_on_b.iter().all(|r| matches!(r, Routed::Page { .. })));
    assert_eq!(q_again, Routed::Dropped("unmatched_repeat"));
    assert_eq!(to_a.len(), 5, "p, q, p up, q repeat, the shell's q up: {to_a:?}");
    assert_eq!(to_b.len(), 2, "{to_b:?}");
}

/// CHECK (fix 4): a new gesture on B while A's momentum is still arriving; wheels without
/// phases; MayBegin and Cancelled.
#[test]
fn r_recheck2_c4_a_new_gesture_on_b_during_the_momentum_of_a() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    let route_a = live(&mut f, a);
    let (ta, tb) = (f.target(a), f.target(b));
    let n = Phase::None;
    for (p, m) in [
        (Phase::MayBegin, n),
        (Phase::Began, n),
        (Phase::Changed, n),
        (Phase::Ended, n),
        (n, Phase::Began),
        (n, Phase::Changed),
    ] {
        let r = f.c.send_input(
            &f.shell,
            Some(route_a),
            wheel(if p == Phase::Ended || p == Phase::MayBegin { 0 } else { 12 }, p, m),
        );
        assert!(matches!(r, Routed::Page { .. }), "{p:?} {m:?}: {r:?}");
    }
    f.c.select(&mut f.shell, b);
    let route_b = live(&mut f, b);
    let stale_1 = f.c.send_input(&f.shell, Some(route_b), wheel(9, n, Phase::Changed));
    let notch = f.c.send_input(&f.shell, Some(route_b), wheel(40, n, n));
    let stale_2 = f.c.send_input(&f.shell, Some(route_b), wheel(8, n, Phase::Changed));
    let began = f.c.send_input(&f.shell, Some(route_b), wheel(10, Phase::Began, n));
    let stale_3 = f.c.send_input(&f.shell, Some(route_b), wheel(7, n, Phase::Changed));
    let stale_end = f.c.send_input(&f.shell, Some(route_b), wheel(0, n, Phase::Ended));
    let changed = f.c.send_input(&f.shell, Some(route_b), wheel(10, Phase::Changed, n));
    let cancelled = f.c.send_input(&f.shell, Some(route_b), wheel(0, Phase::Cancelled, n));
    let after_cancel = f.c.send_input(&f.shell, Some(route_b), wheel(6, n, Phase::Began));
    f.run_for(Duration::from_millis(150));
    let (to_a, to_b) = (kinds_for(&f, ta), kinds_for(&f, tb));
    eprintln!(
        "RC2 {}",
        json!({"test": "gesture_on_b_during_momentum_of_a", "stale": format!("{:?}", [&stale_1, &stale_2, &stale_3, &stale_end]),
        "notch": format!("{notch:?}"), "began": format!("{began:?}"), "changed": format!("{changed:?}"), "cancelled": format!("{cancelled:?}"),
        "momentum_after_cancel": format!("{after_cancel:?}"), "tab_a_wheels": to_a.len(), "tab_b_wheels": to_b.len()})
    );
    for r in [&stale_1, &stale_2, &stale_3, &stale_end, &after_cancel] {
        assert_eq!(*r, Routed::Dropped("unmatched_scroll"));
    }
    for r in [&notch, &began, &changed, &cancelled] {
        assert!(matches!(r, Routed::Page { .. }), "{r:?}");
    }
    assert_eq!(to_a.len(), 7, "six of its own and the shell's momentum end: {to_a:?}");
    assert_eq!(to_b.len(), 4, "{to_b:?}");
}

/// OBSERVATION (fix 4, by the rule as written): a gesture whose first event was dropped (it
/// began in the refresh before the new document was on screen) is dropped whole, momentum
/// included, however long the fingers stay down. Before round 2 it scrolled from the first
/// event after the page was shown. Printed, not asserted.
#[test]
fn r_recheck2_c5_a_gesture_that_began_before_the_page_was_shown() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let route_1 = live(&mut f, a);
    f.shell.navigate(a, "https://alice.test/next", NavCause::User).unwrap();
    let n = Phase::None;
    // The user starts scrolling while the new document is on its way.
    let mut began = None;
    let route_2 = loop {
        f.step();
        match f.c.route(&f.shell) {
            Some(r) if r.generation != route_1.generation => break r,
            Some(_) => {}
            None => {
                if began.is_none() {
                    began = Some(f.c.send_input(&f.shell, None, wheel(10, Phase::Began, n)));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let rest: Vec<Routed> =
        (0..20).map(|_| f.c.send_input(&f.shell, Some(route_2), wheel(10, Phase::Changed, n))).collect();
    let lifted = f.c.send_input(&f.shell, Some(route_2), wheel(0, Phase::Ended, n));
    let momentum: Vec<Routed> =
        (0..10).map(|_| f.c.send_input(&f.shell, Some(route_2), wheel(8, n, Phase::Changed))).collect();
    let dropped = rest.iter().chain(&momentum).filter(|r| matches!(r, Routed::Dropped(_))).count();
    eprintln!(
        "RC2 {}",
        json!({"test": "gesture_began_before_shown", "began": format!("{began:?}"), "first_changed": format!("{:?}", rest[0]),
        "lifted": format!("{lifted:?}"), "dropped_of_30": dropped})
    );
}

/// CHECK (fix 2): what a size fault leaves behind. The tab alone ends; nothing is sent again
/// for it; the hidden tab of the same host is not timed while hidden and shows at the new
/// size when selected; a reload binds the faulted tab again and it takes the new size.
#[test]
fn r_recheck2_c6_after_the_size_fault() {
    let mut f = rfx();
    let a = f.open("https://alice.test/", true);
    let b = f.open("https://bob.test/", false);
    live(&mut f, a);
    f.until(|f| f.tab(a).layer_size);
    let host = f.shell.supervisor().slot(&slot()).unwrap().host;
    let (ta, tb) = (f.target(a), f.target(b));
    remote(&mut f, a, json!({"layer_delay_ms": null}));
    f.run_for(Duration::from_millis(50));
    let geometry = Geometry { width: 640, height: 400, scale_120: 120 };
    let wanted = (geometry.content().width, geometry.content().height);
    f.c.resize(geometry);
    let asked = Instant::now();
    f.until_for(12, |f| f.tab(a).panel.is_some().then_some(()));
    let a_ended = asked.elapsed().as_secs_f64();
    let faults_then = f.c.stats().tab_faults.len();
    f.run_for(Duration::from_millis(2500));
    let last = f.frames.last().unwrap().report.clone();
    let row_a = json!({"a_ended_s": a_ended, "panel": format!("{:?}", f.tab(a).panel), "binding": f.tab(a).binding.is_some(),
        "remote_in_scene": last.remote.is_some(), "faults": (faults_then, f.c.stats().tab_faults.len()),
        "deadline": f.c.deadline().is_some(), "b_hidden": format!("{:?}", f.tab(b).panel), "errors": f.c.errors().len(),
        "same_host": f.shell.supervisor().slot(&slot()).unwrap().host == host});
    // B is shown. The fake host answers a hidden target at once, so B already has the new
    // size: it shows it and is not timed.
    f.c.select(&mut f.shell, b);
    live(&mut f, b);
    let b_size = f.until(|f| f.tab(b).layer_size.filter(|s| (s.width as u32, s.height as u32) == wanted));
    f.run_for(Duration::from_millis(1500));
    // The host answers again; the user reloads A.
    remote(&mut f, b, json!({"layer_delay_ms": 0}));
    f.c.select(&mut f.shell, a);
    f.shell.reload(a, NavCause::User).unwrap();
    live(&mut f, a);
    let size = f.until(|f| f.tab(a).layer_size.filter(|s| (s.width as u32, s.height as u32) == wanted));
    let row = json!({"a": row_a, "b_shown_at": [b_size.width, b_size.height], "b_panel": format!("{:?}", f.tab(b).panel),
        "a_after_reload": [size.width, size.height], "a_new_target": f.target(a) != ta, "tb": tb,
        "same_host_after": f.shell.supervisor().slot(&slot()).unwrap().host == host});
    eprintln!("RC2 {}", json!({"test": "after_size_fault", "row": row}));
    assert_eq!(row["a"]["panel"], json!("Some(TabFault(\"layer_config_timeout\"))"), "{row:#}");
    assert_eq!(row["a"]["binding"], json!(false));
    assert_eq!(row["a"]["remote_in_scene"], json!(false));
    assert_eq!(row["a"]["faults"], json!([1, 1]));
    assert_eq!(row["a"]["deadline"], json!(false));
    assert_eq!(row["a"]["b_hidden"], json!("None"));
    assert_eq!(row["a"]["errors"], json!(0));
    assert!((7.5..9.5).contains(&a_ended), "{row:#}");
    assert_eq!(row["b_panel"], json!("None"), "{row:#}");
    assert_eq!(row["same_host_after"], json!(true));
}

/// CHECK (fix 2): an answer for an older size never confirms a newer one, and never shows
/// more than its own size.
#[test]
fn r_recheck2_c7_an_older_answer_does_not_confirm_a_newer_size() {
    let mut f = rfx();
    let tab = f.open("https://alice.test/", true);
    live(&mut f, tab);
    f.until(|f| f.tab(tab).layer_size);
    remote(&mut f, tab, json!({"layer_delay_ms": 600}));
    f.run_for(Duration::from_millis(50));
    let s1 = Geometry { width: 520, height: 340, scale_120: 120 };
    let s2 = Geometry { width: 700, height: 460, scale_120: 120 };
    f.c.resize(s1);
    f.run_for(Duration::from_millis(100));
    remote(&mut f, tab, json!({"layer_delay_ms": null}));
    f.run_for(Duration::from_millis(30));
    f.c.resize(s2);
    let (c1, c2) = (s1.content(), s2.content());
    let mut rows = vec![];
    let end = Instant::now() + Duration::from_millis(2500);
    let mut over = 0;
    while Instant::now() < end {
        f.step();
        let shown = f.frames.last().unwrap().report.remote_size;
        if shown.is_some_and(|s| s.0 > c1.width || s.1 > c1.height) {
            over += 1;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let confirmed = f.tab(tab).layer_size.map(|s| (s.width, s.height));
    rows.push(json!({"s1": [c1.width, c1.height], "s2": [c2.width, c2.height], "confirmed": confirmed,
        "shown": f.frames.last().unwrap().report.remote_size, "frames_larger_than_s1": over,
        "still_waiting": f.c.deadline().is_some(), "panel": format!("{:?}", f.tab(tab).panel)}));
    eprintln!("RC2 {}", json!({"test": "older_answer", "rows": rows}));
    assert_eq!(over, 0);
    assert_eq!(confirmed, Some((c1.width as f64, c1.height as f64)));
    assert!(f.c.deadline().is_some(), "the newer size counts as answered");
}
