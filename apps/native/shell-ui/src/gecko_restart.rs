//! A quick in-process gate before a second launch. The independent verifier
//! still checks all identities, role starts and exits after both lifetimes.
use super::*;
use native_shell::Binding;
use std::collections::BTreeSet;

const PAGE: &str = "http://motion.localhost:18080/fixture.html";

#[cfg(all(feature = "test-support", debug_assertions))]
#[path = "gecko_queue_ui.rs"]
mod controls;

#[cfg(all(feature = "offline-gecko-reopen", debug_assertions))]
#[path = "gecko_import.rs"]
mod importing;

pub fn first_gecko_lifetime_ended(path: &Path) -> bool {
    host_log(path).is_some_and(|text| first_ended(&text))
}

fn host_log(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    const LIMIT: u64 = 16 << 20;
    if path.canonicalize().ok().as_deref() != Some(path) {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.nlink() == 1 && m.len() <= LIMIT)
    {
        return None;
    }
    let mut bytes = Vec::new();
    if file.take(LIMIT + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > LIMIT {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn first_ended(lines: &str) -> bool {
    let mut admitted = 0;
    let mut reaped = 0;
    let mut retired = 0;
    let mut complete = false;
    let mut begin = 0;
    let mut opens = 0;
    for line in lines.lines() {
        if !line.starts_with("AXP1 ") && !line.starts_with("AXREADY ") {
            continue;
        }
        if complete
            || line.starts_with("AXP1 failure=")
            || line.starts_with("AXP1 stopping=")
            || line.starts_with("AXP1 peer manager failed")
        {
            return false;
        }
        if line == "AXREADY begin" {
            begin += 1;
        }
        if line == "AXREADY open" {
            opens += 1;
        }
        if line.starts_with("AXP1 admitted ") {
            admitted += 1;
        }
        if line.starts_with("AXP1 reaped ") {
            if !line.ends_with(" status=0") {
                return false;
            }
            reaped += 1;
        }
        if line.starts_with("AXP1 retired ") {
            retired += 1;
        }
        if let Some(record) = line.strip_prefix("AXP1 complete owned=") {
            let Some((owned, rest)) = record.split_once(" reaped=") else {
                return false;
            };
            if !owned
                .parse::<u32>()
                .is_ok_and(|n| n <= 24 && n + retired == admitted)
                || rest != format!("{owned} host_reaped=true host_clean=true")
            {
                return false;
            }
            complete = true;
        }
    }
    begin == 1 && opens == 3 && complete && admitted > 0 && admitted == reaped
}

#[test]
fn restart_requires_one_finished_lifetime() {
    let report = "AXREADY begin\nAXREADY open\nAXREADY open\nAXREADY open\n\
        AXP1 admitted role=content pid=11 child=2\nAXP1 reaped role=content pid=11 status=0\n\
        AXP1 complete owned=1 reaped=1 host_reaped=true host_clean=true\n";
    assert!(first_ended(report));
    assert!(first_ended(&report.replace(
        "AXP1 complete owned=1 reaped=1",
        "AXP1 retired role=content pid=11 child=2 version=3\nAXP1 complete owned=0 reaped=0"
    )));
    for line in report.lines() {
        let single = format!("{line}\n");
        assert!(!first_ended(&report.replacen(&single, "", 1)));
        assert!(!first_ended(&report.replacen(
            &single,
            &single.repeat(2),
            1
        )));
    }
    for (good, bad) in [
        ("owned=1", "owned=2"),
        ("reaped=1", "reaped=0"),
        ("status=0", "status=9"),
        ("host_clean=true", "host_clean=false"),
        ("host_reaped=true", "host_reaped=false"),
        ("AXREADY begin", "AXP1 failure=host_tree\nAXREADY begin"),
    ] {
        assert!(!first_ended(&report.replace(good, bad)));
    }
    assert!(!first_ended(&format!(
        "{report}AXP1 admitted role=content pid=9 child=3\n"
    )));
    assert!(!first_ended(&format!("{report}AXREADY begin\n")));
}

// Wait for paint, an unmasked, input-ready tab and matching title + pixels,
// without adding the two later counter changes to the first-frame timing.
fn initial(engine: &mut Engine, id: TabId, start: Instant) -> (Binding, Motion, u128) {
    let mut ready = None;
    let mut commit = None;
    let mut image = None;
    let mut paint = None;
    let mut title = None;
    let mut uncovered = None;
    let mut longest_tick = 0;
    let mut longest_wait = 0;
    let mut refreshes = 0;
    loop {
        let tick = Instant::now();
        engine.tick();
        let tick_us = tick.elapsed().as_micros();
        let b = engine.browser();
        assert_eq!(b.visible(), Some(id));
        let t = b.tab(id).unwrap();
        assert!(t.panel.is_none() && t.nav.failure().is_none() && engine.errors().is_empty());
        let Content::Image(view) = engine.content() else {
            panic!("software compositor required")
        };
        if let Some((tx, _)) = view.latest.lock().unwrap().as_ref() {
            view.painted
                .fetch_max(*tx, std::sync::atomic::Ordering::AcqRel);
        }
        if let Some(bound) = t.binding
            && b.shell().supervisor().is_ready(bound.host)
        {
            ready.get_or_insert(start.elapsed().as_micros());
            if t.nav.url() == PAGE && t.nav.host_generation() >= 2 {
                commit.get_or_insert(start.elapsed().as_micros());
                if image.is_none() {
                    longest_tick = longest_tick.max(tick_us);
                    refreshes += 1;
                    let now = start.elapsed().as_micros();
                    if t.cover.painted() && t.cover.generation() == t.nav.host_generation() {
                        paint.get_or_insert(now);
                    }
                    if t.accepts_input() && !t.cover.covered() {
                        uncovered.get_or_insert(now);
                    }
                    if Motion::parse_title(&t.title, 'A', 'N').is_some() {
                        title.get_or_insert(now);
                    }
                }
                if t.accepts_input()
                    && !t.cover.covered()
                    && let Some(r) = engine.compositor().last_report()
                    && r.selected == Some(id)
                    && r.address == PAGE
                    && !r.covered
                    && let Some((target, frame, (doc, nav))) = r.content
                    && target == bound.target
                    && doc == nav
                    && doc == t.nav.host_generation()
                    && frame > 0
                    && let Some(pixels) = *view.sample.lock().unwrap()
                    && let Some(row) = engine
                        .tabs()
                        .into_iter()
                        .find(|row| row.id == id && row.selected && !row.covered)
                    && InputState::Empty.matches(&row.title, &pixels)
                    && let Some(motion) = Motion::matching_pixels(&row.title, &pixels, 'A', 'N')
                {
                    let matched = start.elapsed().as_micros();
                    if image.is_none() {
                        println!(
                            "GECKO_PHASE first_paint_us={} uncovered_us={} title_us={} ticks={refreshes} max_tick_us={longest_tick} max_wait_us={longest_wait}",
                            paint.unwrap(),
                            uncovered.unwrap(),
                            title.unwrap()
                        );
                    }
                    let (at, first, initial) =
                        *image.get_or_insert((matched, motion.document, motion.frames == 0));
                    assert_eq!(motion.document, first);
                    if motion.frames > 0 {
                        println!(
                            "GECKO_INITIAL ready_us={} commit_us={} first_pixels_us={at} first_live_us={matched} zero_raf={}",
                            ready.unwrap(),
                            commit.unwrap(),
                            u8::from(initial)
                        );
                        return (bound, motion, matched);
                    }
                }
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "missing cold frame ready={ready:?} commit={commit:?}"
        );
        let wait = Instant::now();
        engine.browser_mut().wait(Duration::from_millis(5));
        if commit.is_some() && image.is_none() {
            longest_wait = longest_wait.max(wait.elapsed().as_micros());
        }
    }
}

fn receipts(count: usize) {
    let requests = crate::fixtures::requests();
    let hits = requests
        .iter()
        .filter(|r| format!("http://{}{}", r.host, r.path) == PAGE)
        .inspect(|r| assert_eq!(crate::fixtures::engine_of(&r.user_agent, &r.ch_ua), "gecko"))
        .count();
    assert_eq!(hits, count, "unexpected reload or missing request");
}

#[test]
#[ignore = "signed isolated Gecko stage, no display"]
fn close_before_the_first_handshake() {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (_server, _work, mut engine) = product_fixture();
    let id = engine.new_tab(true).unwrap();
    engine.edit_address(PAGE);
    engine.submit_address().unwrap();
    let b = engine.browser();
    let tab = b.tab(id).unwrap();
    let host = tab.binding.unwrap().host;
    let sup = b.shell().supervisor();
    let pid = sup.host_pid(host).unwrap();
    assert_eq!(sup.hosts(), [host]);
    assert!(!sup.is_ready(host) && native_engine::process::live_host(pid));
    // loading comes from the host. The address and cover are already
    // pending locally before the first host event can be processed.
    assert!(engine.busy() && tab.nav.generation() == 0 && tab.nav.host_generation() == 0);
    assert!(tab.cover.covered() && !tab.accepts_input() && tab.panel.is_none());
    assert_eq!(tab.nav.pending().unwrap().url, PAGE);
    // Drop the real shell in this input turn. Do not refresh it, alter
    // deadlines, or send a command to the unverified host.
    let before_drop = Instant::now();
    drop(engine);
    let drop_us = before_drop.elapsed().as_micros();
    assert!(!native_engine::process::live_host(pid));
    assert!(crate::fixtures::requests().is_empty());
    println!("GECKO_CONNECTING_CANCEL ready=0 requests=0 reaped=1 drop_us={drop_us}");
}

#[test]
#[ignore = "signed isolated Gecko stage, no display"]
fn close_after_fog_init_returns() {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (_server, work, mut engine) = product_fixture();
    let log = work.join("host.log");
    let mut observation = Observation::new();
    let id = engine.open(PAGE, true).unwrap();
    engine.set_page_focus(true);
    let document = expect_motion(&mut observation, &mut engine, id, PAGE, InputState::Empty);
    let shown = engine.browser().tab(id).unwrap().binding.unwrap();
    loop {
        engine.tick();
        let Content::Image(view) = engine.content() else {
            panic!("software compositor required")
        };
        if let Some((txn, _)) = view.latest.lock().unwrap().as_ref() {
            view.painted
                .fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
        }
        let t = engine.browser().tab(id).unwrap();
        assert!(engine.errors().is_empty() && t.panel.is_none() && t.accepts_input());
        assert_eq!(t.binding, Some(shown));
        if host_log(&log).is_some_and(|text| text.lines().any(|l| l == "AXFOG start_returned")) {
            assert_eq!(
                Motion::parse_title(&t.title, 'A', 'N').unwrap().document,
                document.document
            );
            break;
        }
        assert!(
            observation.start.elapsed() < Duration::from_secs(15),
            "library start not observed"
        );
        engine.browser_mut().wait(Duration::from_millis(5));
    }
    let before = Instant::now();
    drop(engine);
    let drop_us = before.elapsed().as_micros();
    receipts(1);
    println!("GECKO_INIT_CLOSE samples=3 requests=1 drop_us={drop_us}");
    let text = host_log(&log).unwrap();
    assert!(
        text.lines()
            .any(|l| l.starts_with("AXP1 complete ") && l.ends_with("host_clean=true")),
        "host did not exit cleanly after library startup"
    );
}

#[test]
#[ignore = "signed isolated Gecko stage, no display"]
fn normal_idle_then_cold_return() {
    restart(false);
}

#[test]
#[ignore = "signed isolated Gecko stage, no display"]
fn replace_a_load_while_the_old_host_is_stopping() {
    restart(true);
}

// Perform the user actions in one input turn. After the ordinary ten
// second idle timer the host slot has no current host, but it is still
// reserved by the old one until all its processes are gone.
fn queued(engine: &Engine, id: TabId, expected: &str) -> bool {
    let b = engine.browser();
    assert_eq!(b.visible(), Some(id));
    let tab = b.tab(id).unwrap();
    let state = b.shell().supervisor().slot(&tab.slot).unwrap();
    assert!(state.reaping && state.host.is_none() && !state.reap_timed_out);
    assert!(tab.binding.is_none() && tab.loading && tab.panel.is_none());
    assert_eq!(b.shell().waiting_for_host(id), Some(expected));
    assert!(!tab.accepts_input());
    assert!(engine.busy(), "queued load was mistaken for a blank tab");
    let view = engine.address().unwrap();
    assert!(!view.editing && view.covered && view.text.is_empty());
    view.pending.as_deref() == Some(expected)
}

fn restart(overlap: bool) {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (server, _work, mut engine) = product_fixture();
    let cancelled = server.url("alice");
    let superseded = server.url("carol");
    let mut hints = 0;
    let mut run = Observation::new();
    let mut targets = BTreeSet::new();
    let mut pages = BTreeSet::new();
    let mut owner = None;
    let mut id = engine.new_tab(true).unwrap();
    let mut last_open = 0;
    for n in 1..=4 {
        assert!(engine.browser().tab(id).unwrap().binding.is_none());
        if overlap && n == 4 {
            engine.edit_address(&cancelled);
            engine.submit_address().unwrap();
            hints += usize::from(queued(&engine, id, &cancelled));
            let closed = engine.close(id).unwrap();
            assert!(closed.failed.is_none() && engine.browser().tab(id).is_none());
            assert!(engine.browser().shell().waiting_for_host(id).is_none());
            id = closed.opened.unwrap();
            engine.edit_address(&superseded);
            engine.submit_address().unwrap();
            hints += usize::from(queued(&engine, id, &superseded));
        }
        engine.edit_address(PAGE);
        let start = Instant::now();
        engine.submit_address().unwrap();
        let returned = start.elapsed().as_micros();
        if overlap && n == 4 {
            hints += usize::from(queued(&engine, id, PAGE));
            receipts(3);
            println!("GECKO_QUEUE closed=1 replaced=1 pending_hints={hints} retained=1");
        }
        engine.set_page_focus(true);
        let (bound, first, matched) = initial(&mut engine, id, start);
        assert!(targets.insert(bound.target) && pages.insert(first.document));
        let pid = engine
            .browser()
            .shell()
            .supervisor()
            .host_pid(bound.host)
            .unwrap();
        let initial_owner = *owner.get_or_insert((bound.host, pid));
        if n < 4 {
            assert_eq!(initial_owner, (bound.host, pid));
        } else {
            assert_ne!(initial_owner.0, bound.host);
            assert_ne!(initial_owner.1, pid);
        }
        let m = expect_motion(&mut run, &mut engine, id, PAGE, InputState::Empty);
        assert_eq!(m.document, first.document);
        assert!(m.counter > first.counter && m.frames > first.frames);
        receipts(n);
        println!("GECKO_TAB n={n} dispatch_us={returned} first_live_us={matched} samples=3");
        if n == 4 {
            assert!(engine.browser().shell().waiting_for_host(id).is_none());
            assert!(engine.address().unwrap().pending.is_none());
            for url in [&cancelled, &superseded] {
                assert!(
                    !crate::fixtures::requests()
                        .iter()
                        .any(|r| format!("http://{}{}", r.host, r.path) == *url)
                );
            }
            if overlap {
                assert_eq!(
                    hints, 3,
                    "the current pending address must follow the queued load"
                );
            }
            break;
        }
        if n == 3 {
            press(&mut engine, id, "tab", "", 0);
            expect_motion(&mut run, &mut engine, id, PAGE, InputState::Focused);
            type_fixture_marker(&mut engine);
            assert_eq!(
                expect_motion(&mut run, &mut engine, id, PAGE, InputState::Typed).document,
                first.document
            );
        }
        let slot = engine.browser().tab(id).unwrap().slot.clone();
        let closed = Instant::now();
        let close = engine.close(id).unwrap();
        assert!(close.failed.is_none());
        id = close.opened.unwrap();
        loop {
            engine.tick();
            let b = engine.browser();
            assert!(
                b.shell().tabs().count() == 1
                    && b.visible() == Some(id)
                    && b.tab(id).unwrap().binding.is_none()
            );
            let sup = b.shell().supervisor();
            let state = sup.slot(&slot).unwrap();
            assert_eq!(state.strikes, 0);
            assert!(!state.reap_timed_out);
            let elapsed = closed.elapsed();
            if n < 3 {
                assert!(
                    sup.is_ready(bound.host) && state.host == Some(bound.host) && !state.reaping
                );
                if elapsed >= Duration::from_millis(130) {
                    break;
                }
            } else if overlap && state.reaping {
                assert_eq!(sup.hosts(), vec![bound.host]);
                assert!(state.host.is_none() && !sup.is_ready(bound.host));
                assert!(elapsed >= Duration::from_secs(10) && elapsed <= Duration::from_secs(30));
                println!(
                    "GECKO_STOPPING prior_targets=3 last_ready_us={last_open} reaping_us={}",
                    elapsed.as_micros()
                );
                break;
            } else if sup.hosts().is_empty() {
                assert!(!overlap, "missed the stopping phase");
                assert!(state.host.is_none() && !state.reaping);
                assert!(elapsed >= Duration::from_secs(10) && elapsed <= Duration::from_secs(30));
                assert!(first_gecko_lifetime_ended(engine.host_log()));
                receipts(3);
                println!(
                    "GECKO_IDLE prior_targets=3 last_present_us={last_open} first_absent_us={} clean=true",
                    elapsed.as_micros()
                );
                break;
            } else {
                assert_eq!(sup.hosts(), vec![bound.host]);
                last_open = elapsed.as_micros();
            }
            assert!(elapsed < Duration::from_secs(30));
            engine.browser_mut().wait(Duration::from_millis(10));
        }
    }
    println!("GECKO_RESTART distinct=4 requests=4 retained_warm=2 cold_return=1 empty_input=1");
}
