//! Page-driven latest-state messages on the surface channel (contract §7.4, §10, §11),
//! from the security review of M0-X3b fix round b3 (findings 3 and 4) and the contract
//! proposal of `89c2f87ae`.
//!
//! This file uses only the receiver API that existed before the change, so it runs against
//! the old receiver too: there, the hold tests fail (an early TEXT_INPUT or CURSOR was
//! dropped as stale) and the flood tests fail with `flood`.

use native_surface::state::*;
use native_surface::wire::*;
use std::result::Result;

const TOKEN: [u8; 32] = [5; 32];
const HOST: u32 = 77;
const T: u64 = 1;
const U: u64 = 2;
const ID: u32 = 4;
const SIDE: u32 = 64;
const ORIGIN_A: OriginId = 10;
const ORIGIN_B: OriginId = 20;
const START: u64 = 1_000_000_000;
const REFRESH_NS: u64 = 8_333_333;

struct Rig {
    rx: Receiver,
    seq: u64,
    now: u64,
}

impl Rig {
    /// Two targets, both visible and focused (a split view), generation (1, 1).
    fn new() -> Rig {
        let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(START);
        let connect = Msg::Connect(Connect {
            token: TOKEN,
            host_pid: HOST,
            version_major: VERSION_MAJOR,
            version_minor: 0,
            capabilities: CAPS_MASK,
        });
        let mut out = Vec::new();
        rx.on_message(&decode(encode(1, &connect).unwrap().as_bytes()).unwrap(), HOST, None, START, &mut out).unwrap();
        for target in [T, U] {
            rx.bind_target(target, ID, (1, 1), ORIGIN_A).unwrap();
            rx.note_config(&TargetConfig {
                target,
                config_seq: 1,
                logical_width: SIDE,
                logical_height: SIDE,
                scale_120: 120,
                color: ColorSpace::Srgb,
                flags: CONFIG_VISIBLE | CONFIG_FOCUSED,
                frame_rate: 120,
            })
            .unwrap();
        }
        Rig { rx, seq: 1, now: START }
    }

    fn host(&mut self, msg: Msg) -> Result<Vec<Action>, Failure> {
        let envelope = decode(encode(self.seq + 1, &msg).unwrap().as_bytes()).unwrap();
        let mut out = Vec::new();
        self.rx.on_message(&envelope, HOST, None, self.now, &mut out)?;
        self.seq += 1;
        Ok(out)
    }

    fn commit(&mut self, target: u64, generation: u64, origin: OriginId) -> Vec<Action> {
        let mut out = Vec::new();
        self.rx.commit(target, (generation, generation), origin, &mut out).unwrap();
        out
    }

    /// One display refresh: the heartbeat keeps the host alive, then the shell's tick.
    fn refresh(&mut self) -> Vec<Action> {
        self.now += REFRESH_NS;
        let mut out = Vec::new();
        self.rx.tick(self.now, &mut out).unwrap();
        out
    }
}

fn text(target: u64, generation: u64, mode: TextMode, x: i32) -> Msg {
    Msg::TextInput(TextInput {
        target,
        document_generation: generation,
        input_seq: 0,
        caret: Rect { x, y: 2, width: 1, height: 12 },
        mode,
        composing: false,
    })
}

fn cursor(target: u64, generation: u64, kind: u16) -> Msg {
    Msg::Cursor(Cursor {
        target,
        document_generation: generation,
        buffer_id: 0,
        kind,
        hotspot_x: 0,
        hotspot_y: 0,
        width: 0,
        height: 0,
        scale_120: 120,
    })
}

fn secure(actions: &[Action]) -> Vec<bool> {
    actions
        .iter()
        .filter_map(|a| if let Action::SecureInput { enabled, .. } = a { Some(*enabled) } else { None })
        .collect()
}

fn ui_updates(actions: &[Action]) -> usize {
    actions.iter().filter(|a| matches!(a, Action::SetCursor { .. } | Action::TextInput { .. })).count()
}

fn last_cursor(actions: &[Action]) -> Option<u16> {
    actions.iter().rev().find_map(|a| if let Action::SetCursor { kind, .. } = a { Some(*kind) } else { None })
}

fn last_caret_x(actions: &[Action]) -> Option<i32> {
    actions.iter().rev().find_map(|a| if let Action::TextInput { caret, .. } = a { Some(caret.x) } else { None })
}

// ---------------------------------------------------------------------------------------
// Finding 3: hold an early TEXT_INPUT or CURSOR for its commit

/// A login page focuses its password field while it loads. The host's TEXT_INPUT for the
/// new document travels on the surface channel and its commit on the control channel; the
/// two are not ordered, so the TEXT_INPUT can arrive first. It must turn secure keyboard
/// entry on at the commit, not be dropped as stale (which left the first keys of the
/// password typed with secure entry off until the caret moved).
#[test]
fn an_early_password_text_input_turns_secure_entry_on_at_its_commit() {
    let mut rig = Rig::new();
    let early = rig.host(text(T, 2, TextMode::Password, 2)).unwrap();
    assert!(early.is_empty(), "nothing of document 2 may show before its commit: {early:?}");
    let commit = rig.commit(T, 2, ORIGIN_B);
    assert_eq!(secure(&commit), vec![true], "the commit did not turn secure entry on: {commit:?}");
    let navigate = commit.iter().position(|a| matches!(a, Action::Navigate { .. })).unwrap();
    let text_input = commit.iter().position(|a| matches!(a, Action::TextInput { mode: TextMode::Password, .. }));
    assert!(text_input.is_some_and(|at| at > navigate), "the held state comes after the commit's resets: {commit:?}");
}

/// The same for the cursor: a page that sets `cursor: text` while it loads.
#[test]
fn an_early_cursor_is_applied_at_its_commit() {
    let mut rig = Rig::new();
    assert!(rig.host(cursor(T, 2, 7)).unwrap().is_empty());
    let commit = rig.commit(T, 2, ORIGIN_B);
    let reset = commit.iter().position(|a| matches!(a, Action::ResetCursor { .. }));
    let set = commit.iter().position(|a| matches!(a, Action::SetCursor { kind: 7, .. }));
    assert!(set.is_some(), "the held cursor was lost: {commit:?}");
    assert!(reset.is_none_or(|reset| reset < set.unwrap()), "the commit's reset came after the held cursor");
}

/// A state held for document 3 waits through the commit of document 2 and applies at 3's.
#[test]
fn a_held_state_waits_through_an_older_commit() {
    let mut rig = Rig::new();
    rig.host(text(T, 3, TextMode::Password, 2)).unwrap();
    assert!(secure(&rig.commit(T, 2, ORIGIN_A)).is_empty(), "document 3's state applied to document 2");
    assert_eq!(secure(&rig.commit(T, 3, ORIGIN_B)), vec![true]);
}

/// Never under the wrong document: a state of an older document is dropped, and a state
/// held for a document that never commits (a cancelled navigation) is dropped by the next
/// commit after it.
#[test]
fn a_state_for_another_document_never_applies() {
    let mut rig = Rig::new();
    rig.commit(T, 2, ORIGIN_A);
    assert!(rig.host(text(T, 1, TextMode::Password, 2)).unwrap().is_empty(), "a stale state applied");
    rig.host(text(T, 3, TextMode::Password, 2)).unwrap();
    let commit = rig.commit(T, 4, ORIGIN_B);
    assert!(secure(&commit).is_empty() && ui_updates(&commit) == 0, "document 3's state applied to 4: {commit:?}");
    assert!(rig.refresh().is_empty());
}

// ---------------------------------------------------------------------------------------
// Proposal 89c2f87ae and finding 4: a rate a page controls is never fatal

/// X3b security re-check b2, N1: a page that moves focus between two text fields made an
/// honest Gecko host send 2,770 TEXT_INPUT a second; under the old fatal budget any page
/// could end its engine host. Here: 20,000 a second for 5 s, alternating kinds (CURSOR and
/// TEXT_INPUT) and targets, so tail replacement alone would not absorb it. The channel
/// stays up, the UI gets a bounded number of updates per refresh, and after each refresh
/// the shell shows the newest state.
#[test]
fn a_latest_state_flood_is_never_fatal_and_stays_bounded() {
    let mut rig = Rig::new();
    // The latest-state budget's defaults (Limits::latest_state_per_second and _burst).
    let (per_second, burst) = (2_000.0, 256.0);
    let (mut sent, mut updates, mut heartbeat) = (0u64, 0usize, 0u64);
    let mut worst_refresh = 0usize;
    let per_refresh = 20_000 * REFRESH_NS / 1_000_000_000; // 166 messages per refresh
    for _ in 0..(5 * 120) {
        let mut this_refresh = 0;
        for index in 0..per_refresh {
            rig.now += REFRESH_NS / per_refresh;
            sent += 1;
            let target = if index % 4 < 2 { T } else { U };
            let msg = if index % 2 == 0 {
                cursor(target, 1, (sent % 35) as u16)
            } else {
                text(target, 1, TextMode::Text, (sent % 60) as i32)
            };
            let actions = rig.host(msg).unwrap_or_else(|f| panic!("message {sent} failed the channel: {f:?}"));
            this_refresh += ui_updates(&actions);
        }
        heartbeat += 1;
        rig.host(Msg::Heartbeat(Heartbeat { sequence: heartbeat, host_time_ns: 0 })).unwrap();
        let flushed = rig.refresh();
        this_refresh += ui_updates(&flushed);
        worst_refresh = worst_refresh.max(this_refresh);
        updates += this_refresh;
    }
    let seconds = (rig.now - START) as f64 / 1e9;
    let bound = burst + per_second * seconds + 4.0 * 5.0 * 120.0;
    assert!((updates as f64) <= bound, "{updates} UI updates for {sent} messages in {seconds:.2} s, bound {bound:.0}");
    assert!(worst_refresh <= 256 + 4, "{worst_refresh} UI updates in one refresh");
    // After the flood: one more message of each kind (values the flood never used), then a
    // refresh, and the shell shows exactly those.
    let mut out = rig.host(cursor(T, 1, 35)).unwrap();
    out.extend(rig.host(text(T, 1, TextMode::Text, 61)).unwrap());
    out.extend(rig.refresh());
    assert_eq!((last_cursor(&out), last_caret_x(&out)), (Some(35), Some(61)), "{out:?}");
    assert!(rig.refresh().is_empty());
}

/// Over budget a value waits for the next refresh. A later value of the same kind and
/// target replaces it and never overtakes it: the shell never goes back to an older state.
#[test]
fn a_deferred_state_is_replaced_never_overtaken() {
    let mut rig = Rig::new();
    let burst = Limits::default().message_burst as u16;
    for kind in 0..(burst + 40) {
        rig.host(cursor(T, 1, kind % 36)).unwrap();
    }
    // The budget refills, but a value is still pending: the next one joins it.
    rig.now += 1_000_000_000;
    rig.host(Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 })).unwrap();
    assert!(rig.host(cursor(T, 1, 33)).unwrap().is_empty(), "overtook a pending older cursor");
    let flushed = rig.refresh();
    assert_eq!(last_cursor(&flushed), Some(33), "{flushed:?}");
    assert!(rig.refresh().is_empty(), "a flushed value came back");
}

/// Fail closed: a TEXT_INPUT that turns secure keyboard entry on is applied at once, even
/// over budget, so a page cannot delay secure entry behind its own flood.
#[test]
fn secure_entry_is_never_deferred() {
    let mut rig = Rig::new();
    let burst = Limits::default().message_burst as i32;
    for x in 0..(burst + 40) {
        rig.host(text(T, 1, TextMode::Text, x % 60)).unwrap();
    }
    let on = rig.host(text(T, 1, TextMode::Password, 3)).unwrap();
    assert_eq!(secure(&on), vec![true], "secure entry waited for the budget: {on:?}");
    // The older pending text-mode state must not follow and turn it off again.
    let flushed = rig.refresh();
    assert!(secure(&flushed).is_empty(), "an older state turned secure entry off: {flushed:?}");
}
