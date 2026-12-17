//! Contract §15 (restart) and the control channel's page-driven kinds (§7.4), from the
//! security review of M0-X3b fix round b3 (findings 1, 2 and 4) and the review of the
//! contract's rules (`native/review/contract-v2-rules`, findings 2 to 4). The restart
//! rules are checked as properties over random failure histories, not as restatements.
//!
//! Untested until real hosts and a supervisor exist: spawning, killing and reaping a host;
//! a shell that joins a receiver failure, a `HostSlot` decision and a `restore_plan`; I4 as
//! a tab that really does not run; and every engine's `restore: full`.

use native_surface::latest::{Commits, ControlReads, Offer, Paced, CONTROL_READS_PER_TARGET_PER_REFRESH};
use native_surface::restart::*;
use native_surface::state::*;
use native_surface::wire::*;
use proptest::prelude::*;
use std::result::Result;

const S: u64 = 1_000_000_000;
const MINUTE: u64 = 60 * S;

// ---------------------------------------------------------------------------------------
// The crash-loop limit, as properties

#[derive(Clone, Debug)]
enum Event {
    /// The current host fails after running `run_s` seconds.
    Fail { run_s: u32, host_fault: bool, reaped: bool },
    /// The user reloads one of the slot's tabs.
    Reload,
    /// An agent explicitly navigates or reloads one of the slot's tabs; it starts a host if
    /// none runs and the slot allows it.
    AgentLoad,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        30 => (prop_oneof![3 => 1u32..120, 2 => 590u32..700, 1 => 700u32..7_200], prop::bool::weighted(0.05), prop::bool::weighted(0.95))
            .prop_map(|(run_s, host_fault, reaped)| Event::Fail { run_s, host_fault, reaped }),
        1 => Just(Event::Reload),
        6 => Just(Event::AgentLoad),
    ]
}

/// Plays a history; returns, per stretch between the user's reloads, (hosts started by the
/// shell or an agent after a failure, healthy runs that ended in a failure, seconds).
fn play(events: &[Event]) -> Vec<(u32, u32, u64)> {
    let mut slot = HostSlot::new(RestartLimits::default());
    let (mut now, mut running) = (0u64, true);
    slot.started(now, Start::User);
    let mut stretches = vec![(0u32, 0u32, 0u64)];
    for event in events {
        match *event {
            Event::Fail { run_s, host_fault, reaped } => {
                if !running {
                    continue; // waiting for the user: nothing runs, nothing fails
                }
                now += run_s as u64 * S;
                let stretch = stretches.last_mut().unwrap();
                stretch.2 += run_s as u64;
                stretch.1 += (run_s as u64 * S >= RestartLimits::default().healthy_run_ns) as u32;
                let kind = if host_fault { FailureKind::HostFault } else { FailureKind::PageCausable };
                match slot.failed(now, kind, reaped) {
                    Decision::Restart => {
                        assert!(!host_fault && reaped, "restarted after a host fault or without reaping");
                        stretch.0 += 1;
                        slot.started(now, Start::Automatic);
                    }
                    Decision::WaitForUser => running = false,
                }
                assert!(slot.strikes() <= RestartLimits::default().max_strikes);
            }
            Event::Reload => {
                slot.user_reloaded();
                if !running {
                    slot.started(now, Start::User);
                    running = true;
                }
                stretches.push((0, 0, 0));
            }
            Event::AgentLoad => {
                // A load in a running host starts nothing; otherwise the agent's load starts a
                // host if the slot allows it, and that costs a strike.
                if !running && slot.may_start(Start::Agent) {
                    slot.started(now, Start::Agent);
                    stretches.last_mut().unwrap().0 += 1;
                    running = true;
                }
                assert!(slot.strikes() <= RestartLimits::default().max_strikes);
            }
        }
    }
    stretches
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    /// Without the user's reload, the hosts the shell and agents start after failures are
    /// at most 3 plus one per healthy run (each at least 10 minutes): a patient page gets
    /// at most 6 an hour after the first 3, a fast loop (no healthy run) at most 3 in
    /// total, however often an agent reloads.
    #[test]
    fn restarts_are_bounded_by_strikes_and_healthy_runs(events in prop::collection::vec(event(), 1..200)) {
        for (restarts, healthy, seconds) in play(&events) {
            prop_assert!(restarts <= 3 + healthy, "{restarts} restarts with {healthy} healthy runs");
            prop_assert!(restarts as u64 <= 3 + seconds / 600, "{restarts} restarts in {seconds} s");
        }
    }

    /// The restore plan: nothing reloads automatically unless the failure names exactly one
    /// tab; a hidden tab never loads unless it is the reloaded one (I4); the named tab never
    /// loads unless it is the reloaded one; a restore only on a host that can load one;
    /// the reloaded tab always loads with its cause.
    #[test]
    fn the_restore_plan_never_loads_what_it_must_not(
        tabs in prop::collection::vec((any::<bool>(), prop::bool::weighted(0.2)), 1..12),
        restore_full in any::<bool>(),
        reload in prop::option::of((0usize..12, prop_oneof![Just(Cause::User), Just(Cause::Agent)])),
    ) {
        let tabs: Vec<TabAtFailure> = tabs
            .iter()
            .enumerate()
            .map(|(i, (visible, caused))| TabAtFailure { target: i as u64 + 1, visible: *visible, caused: *caused })
            .collect();
        let reloaded = reload.map(|(i, cause)| (i as u64 + 1, cause));
        let named = tabs.iter().filter(|t| t.caused).count() == 1;
        for ((target, plan), tab) in restore_plan(&tabs, restore_full, reloaded).into_iter().zip(&tabs) {
            prop_assert_eq!(target, tab.target);
            if let Some((reloaded, cause)) = reloaded.filter(|(t, _)| *t == target) {
                prop_assert_eq!(plan, TabPlan::Load(cause), "tab {}", reloaded);
                continue;
            }
            match plan {
                TabPlan::Load(Cause::Restore) => {
                    prop_assert!(named && tab.visible && !tab.caused && restore_full, "{tab:?}")
                }
                TabPlan::Load(_) => prop_assert!(false, "a {plan:?} the shell did not ask for"),
                TabPlan::WhenShown => prop_assert!(named && !tab.visible && !tab.caused),
                TabPlan::Panel => prop_assert!(!named || tab.caused || (tab.visible && !restore_full)),
            }
        }
    }
}

/// The 21-s loop of b3 finding 2: three restarts, then the user.
#[test]
fn a_slow_crash_loop_stops_after_three_restarts() {
    let mut slot = HostSlot::new(RestartLimits::default());
    let (mut now, mut restarts) = (0, 0);
    slot.started(now, Start::User);
    while slot.failed(now + 21 * S, FailureKind::PageCausable, true) == Decision::Restart {
        now += 21 * S;
        restarts += 1;
        slot.started(now, Start::Automatic);
    }
    assert_eq!(restarts, 3);
}

/// One healthy run removes one strike, not all (review finding 3).
#[test]
fn a_healthy_run_removes_one_strike() {
    let mut slot = HostSlot::new(RestartLimits::default());
    let mut now = 0;
    slot.started(now, Start::User);
    for _ in 0..3 {
        now += S;
        assert_eq!(slot.failed(now, FailureKind::PageCausable, true), Decision::Restart);
        slot.started(now, Start::Automatic);
    }
    now += 11 * MINUTE;
    assert_eq!(slot.failed(now, FailureKind::PageCausable, true), Decision::Restart, "one strike back");
    slot.started(now, Start::Automatic);
    assert_eq!(slot.failed(now + S, FailureKind::PageCausable, true), Decision::WaitForUser);
}

#[test]
fn classification_of_failures() {
    for reason in ["host_died", "host_unresponsive", "fence_timeout", "flood", "connect_timeout"] {
        assert_eq!(FailureKind::of(reason), FailureKind::PageCausable, "{reason}");
    }
    for reason in ["bad_magic", "unknown_buffer", "identity_mismatch"] {
        assert_eq!(FailureKind::of(reason), FailureKind::HostFault, "{reason}");
    }
}

// ---------------------------------------------------------------------------------------
// Review finding 2: cross-document commits and the control pipe

/// At most one commit transaction per target per refresh, showing the last one read; a
/// compromised content process committing as fast as it can costs one transaction per
/// target and refresh.
#[test]
fn commit_runs_collapse_to_one_transaction_per_refresh() {
    let mut commits: Commits<u64> = Commits::default();
    let (mut applied, mut last) = (Vec::new(), 0);
    for refresh in 0..120u64 {
        for i in 0..1_000u64 {
            let generation = refresh * 1_000 + i + 1;
            last = generation;
            if let Some(g) = commits.offer(7, generation) {
                applied.push(g);
            }
        }
        applied.extend(commits.refresh().into_iter().map(|(_, g)| g));
    }
    assert!(applied.len() <= 121, "{} transactions for 120 refreshes", applied.len());
    assert!(applied.windows(2).all(|w| w[0] < w[1]), "never back to an older commit");
    assert_eq!(applied.last(), Some(&last), "the last commit is applied");
}

/// The control pipe is read with backpressure, never a failure: per refresh the shell reads
/// at most the budget for the open targets and leaves the rest in the pipe, so a host whose
/// page logs or asks in a loop waits in its writer and nothing ends.
#[test]
fn the_control_pipe_is_read_with_backpressure_not_a_failure() {
    let mut reads = ControlReads::default();
    let mut queued = 0u64;
    let mut read = 0u64;
    for refresh in 0..(10 * 120u64) {
        queued += 20_000 / 120; // a page's console loop through an honest host, per refresh
        let open = 1 + (refresh % 3) as usize;
        let mut this_refresh = 0;
        while queued > 0 && reads.may_read(open) {
            queued -= 1;
            this_refresh += 1;
        }
        assert!(this_refresh <= CONTROL_READS_PER_TARGET_PER_REFRESH as u64 * open as u64);
        read += this_refresh;
        reads.refresh();
    }
    assert!(read > 0 && queued > 0, "the rest waits in the pipe");
}

// ---------------------------------------------------------------------------------------
// Attribution and kept state

const TOKEN: [u8; 32] = [6; 32];
const HOST: u32 = 55;

fn connected() -> (Receiver, u64) {
    let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(S);
    let connect = Msg::Connect(Connect {
        token: TOKEN,
        host_pid: HOST,
        version_major: VERSION_MAJOR,
        version_minor: 0,
        capabilities: CAPS_MASK,
    });
    let mut out = Vec::new();
    rx.on_message(&decode(encode(1, &connect).unwrap().as_bytes()).unwrap(), HOST, None, S, &mut out).unwrap();
    rx.bind_target(1, 1, (1, 1), 10).unwrap();
    rx.bind_target(2, 1, (1, 1), 10).unwrap();
    (rx, 2)
}

fn send(rx: &mut Receiver, seq: &mut u64, msg: Msg) -> Result<Disposition, Failure> {
    let envelope = decode(encode(*seq, &msg).unwrap().as_bytes()).unwrap();
    let mut out = Vec::new();
    let result = rx.on_message(&envelope, HOST, None, S, &mut out);
    *seq += 1;
    result
}

#[test]
fn a_failure_names_the_tab_that_caused_it() {
    let (mut rx, mut seq) = connected();
    // A host-driven fault about tab 2 (removing a buffer it never registered).
    let remove = Msg::BufferRemove(BufferRemove { target: 2, buffer_id: 9 });
    assert_eq!(send(&mut rx, &mut seq, remove), Err(Failure("unknown_buffer")));
    assert_eq!(rx.failed_target(), Some(2));

    // A channel-wide failure names no tab.
    let (mut rx, mut seq) = connected();
    send(&mut rx, &mut seq, Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 })).unwrap();
    assert!(send(&mut rx, &mut seq, Msg::Heartbeat(Heartbeat { sequence: 1, host_time_ns: 0 })).is_err());
    assert_eq!(rx.failed_target(), None);
}

/// Held and deferred latest-state values are bounded (one of each kind per target) and
/// forgotten with their tab.
#[test]
fn kept_latest_state_is_bounded_and_closed_with_its_tab() {
    let (mut rx, mut seq) = connected();
    for generation in 2..2_000u64 {
        for target in [1, 2] {
            let text = Msg::TextInput(TextInput {
                target,
                document_generation: generation,
                input_seq: 0,
                caret: Rect { x: 0, y: 0, width: 1, height: 1 },
                mode: TextMode::Password,
                composing: false,
            });
            send(&mut rx, &mut seq, text).unwrap();
        }
    }
    assert_eq!(rx.latest_state_kept(), 2);
    let mut out = Vec::new();
    rx.close_target(1, &mut out);
    assert_eq!(rx.latest_state_kept(), 1);
}

// ---------------------------------------------------------------------------------------
// Finding 1, on the control channel: same-document commits and load state

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Control {
    Title,
    SameDocumentCommit,
    Loading,
}

/// Runs `documents` documents of one tab at `documents_per_second`, each sending a loading
/// state, `steps - 2` same-document commits (about 7,900-character addresses) and a title,
/// evenly spread; the shell flushes once per 120 Hz refresh. Returns (offered, delivered,
/// delivered bytes, seconds).
fn same_document_flood(documents: u64, documents_per_second: u64, steps: u64) -> (usize, usize, usize, f64) {
    let refresh = 8_333_333u64;
    let address = 7_900usize;
    let mut paced: Paced<Control, usize> = Paced::new(2_000, 256);
    let (mut now, mut next_refresh) = (0u64, refresh);
    let (mut offered, mut delivered, mut bytes) = (0usize, 0usize, 0usize);
    for document in 1..=documents {
        // Document `document` commits (cross-document): values of earlier ones are gone.
        for (_, value) in paced.commit(1, document) {
            delivered += 1;
            bytes += value;
        }
        for step in 0..steps {
            now += 1_000_000_000 / documents_per_second / steps;
            let kind = match step {
                0 => Control::Loading,
                s if s == steps - 1 => Control::Title,
                _ => Control::SameDocumentCommit,
            };
            offered += 1;
            if let Offer::Deliver(value) = paced.offer(1, kind, document, document, address, now) {
                delivered += 1;
                bytes += value;
            }
            assert!(paced.kept() <= 3, "{} values kept", paced.kept());
            while now >= next_refresh {
                next_refresh += refresh;
                for (_, _, value) in paced.flush() {
                    delivered += 1;
                    bytes += value;
                }
            }
        }
    }
    (offered, delivered, bytes, now as f64 / 1e9)
}

/// The X3b review's page-only attack (finding 1): each document calls `history.pushState`
/// 198 times with an address of about 7,900 characters, then navigates to the next document
/// of the same site; at 2.5 documents a second that ran out the shell's fatal 4 MB/s byte
/// budget and ended the engine. The review's compromised content process does the same
/// without Gecko's 200-per-10-s limit (here 20 documents and 40,000 commits a second). As
/// page-driven latest state the stream never fails, keeps at most one value per kind, and
/// costs the UI at most the budget plus one value per kind and refresh.
#[test]
fn a_same_document_commit_flood_across_documents_is_coalesced() {
    for (documents, per_second, steps) in [(100, 5, 200), (200, 20, 2_000)] {
        let (offered, delivered, bytes, seconds) = same_document_flood(documents, per_second, steps);
        let bound = 256.0 + 2_000.0 * seconds + 3.0 * 120.0 * seconds + documents as f64;
        assert!((delivered as f64) <= bound, "{delivered} of {offered} delivered in {seconds:.1} s, bound {bound:.0}");
        println!(
            "{{\"experiment\":\"same_document_flood\",\"documents_per_second\":{per_second},\"seconds\":{seconds:.1},\"offered\":{offered},\"offered_bytes\":{},\"delivered\":{delivered},\"delivered_bytes\":{bytes}}}",
            offered * 7_900
        );
    }
}
