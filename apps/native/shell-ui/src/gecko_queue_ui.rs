//! GPUI's test platform, a real signed Gecko host and a software compositor.
//! No native window, system focus, external events or screen measurements.
use super::*;
use crate::model::layout;
use crate::ui::{self, Options, ShellView};
use gpui::{Entity, TestAppContext, VisualTestContext, px, size};
use native_engine::supervisor::{HostId, SlotKey};
use std::sync::atomic::Ordering;

const OTHER: &str = "http://one.localhost:18080/fixture.html?p=B";

struct Controls<'a> {
    view: Entity<ShellView>,
    cx: &'a mut VisualTestContext,
}

impl Controls<'_> {
    fn pump(&mut self) {
        self.view.update(self.cx, |shell, cx| {
            shell.pump(cx);
        });
        self.cx.run_until_parked();
        // Test windows have no OS frame callback. Acknowledge only a
        // transaction handed to GPUI, never an arbitrary compositor image.
        self.view.update(self.cx, |shell, _| {
            if let (Content::Image(shared), Some(txn)) =
                (shell.engine().content(), shell.drawn_txn())
            {
                shared.painted.fetch_max(txn, Ordering::AcqRel);
            }
        });
    }

    fn key(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.pump();
    }

    fn state(&mut self) -> serde_json::Value {
        self.cx.update(|w, cx| self.view.read(cx).state(w, cx))
    }

    fn wait(&mut self) {
        self.view.update(self.cx, |s, _| {
            s.engine_mut().browser_mut().wait(Duration::from_millis(12))
        });
        self.pump();
    }

    fn moving(&mut self, last_txn: &mut u64, expected: &str) -> (Binding, SlotKey, u32) {
        let marker = if expected == PAGE { 'A' } else { 'B' };
        let start = Instant::now();
        let mut prior = None;
        let mut count = 0;
        let mut last_frame = 0;
        loop {
            self.wait();
            let candidate = self.view.update(self.cx, |s, _| {
                let engine = s.engine();
                let b = engine.browser();
                assert!(engine.errors().is_empty());
                assert_eq!(b.shell().tabs().count(), 1);
                let id = b.visible()?;
                let tab = b.tab(id)?;
                let binding = tab.binding?;
                let report = engine.compositor().last_report()?;
                let (target, frame, pair) = report.content?;
                let generation = tab.nav.host_generation();
                let Content::Image(shared) = engine.content() else {
                    panic!("software view required")
                };
                let drawn = s.drawn_txn()?;
                if !tab.accepts_input()
                    || tab.nav.url() != expected
                    || generation < 2
                    || target != binding.target
                    || pair != (generation, generation)
                    || frame <= last_frame
                    || report.selected != Some(id)
                    || report.covered
                    || report.address != expected
                    || b.shell().waiting_for_host(id).is_some()
                    || report.txn <= *last_txn
                    || shared.latest.lock().unwrap().as_ref()?.0 != drawn
                {
                    return None;
                }
                let row = engine
                    .tabs()
                    .into_iter()
                    .find(|row| row.id == id && row.selected && !row.covered)?;
                let pixels = (*shared.sample.lock().unwrap())?;
                if !InputState::Empty.matches(&row.title, &pixels) {
                    return None;
                }
                Some((
                    binding,
                    tab.slot.clone(),
                    Motion::read_page(&row.title, &pixels, marker, 'N')?,
                    report.txn,
                    frame,
                ))
            });
            if let Some((binding, slot, m, txn, frame)) = candidate
                && prior.is_none_or(|old| m.advances(old))
            {
                let state = self.state();
                assert_eq!(state["surface"], "page");
                assert_eq!(state["active_engine"], "Gecko");
                assert_eq!(state["address_view"]["text"], expected);
                assert!(state["address_view"]["pending"].is_null());
                *last_txn = txn;
                last_frame = frame;
                prior = Some(m);
                count += 1;
                if count == 3 {
                    return (binding, slot, m.document);
                }
            }
            if start.elapsed() >= Duration::from_secs(12) {
                let state = self.state();
                self.view.update(self.cx, |s, _| {
                    let e = s.engine();
                    let Content::Image(shared) = e.content() else { unreachable!() };
                    let r = e.compositor().last_report();
                    let image = shared.latest.lock().unwrap().as_ref().map(|(t, img)| (*t, img.width, img.height));
                    let points = shared.sample.lock().unwrap().map(|p| [p[4],p[5],p[6],p[7],p[17]]);
                    eprintln!("GPUI surface={} scale={} dimensions={} selected={} covered={} committed={} txn={:?} frame={:?} image={image:?} drawn={:?} points={points:x?}",
                        state["surface"], state["window"]["scale"], state["content_size"], s.page_confirmed(),
                        r.is_none_or(|r| r.covered), state["address_view"]["text"] == expected,
                        r.map(|r|r.txn), r.and_then(|r| r.content).map(|(_, f, gen_pair)| (f,gen_pair)),s.drawn_txn());
                });
                panic!("GPUI software frame count {count}");
            }
        }
    }

    fn wait_for_normal_stop(&mut self, slot: &SlotKey, original: HostId, closed: Instant) {
        loop {
            self.wait();
            let stopping = self.view.update(self.cx, |s, _| {
                let b = s.engine().browser();
                let sup = b.shell().supervisor();
                let state = sup.slot(slot).unwrap();
                assert_eq!(sup.hosts(), vec![original]);
                assert!(!state.reap_timed_out && state.strikes == 0);
                assert_eq!(state.host, (!state.reaping).then_some(original));
                state.reaping
            });
            assert!(closed.elapsed() < Duration::from_secs(25));
            if stopping {
                assert!(closed.elapsed() >= Duration::from_secs(10));
                return;
            }
        }
    }
}

#[test]
#[ignore = "signed isolated Gecko stage, GPUI test platform, no display"]
fn address_submitted_as_the_last_host_exits() {
    run(false);
    println!(
        "GECKO_QUEUE_UI address=4 closed=3 loading=1 unbound=1 documents=4 samples=12 requests=4"
    );
}

#[test]
#[ignore = "signed isolated Gecko stage, GPUI test platform, no display"]
fn reselect_during_discarded_tab_start() {
    run(true);
    println!(
        "GECKO_DISCARD_UI discarded=1 reselected=1 retained=1 documents=4 samples=12 original=3 replacement=1"
    );
}

fn run(discard: bool) {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (_server, _work, mut engine) = product_fixture();
    engine.new_tab(true).unwrap();
    let mut app = TestAppContext::single();
    app.update(ui::bind_keys);
    let (view, cx) = app.add_window_view(|w, cx| {
        ShellView::new(
            engine,
            Options {
                start_in_address: true,
                ..Options::default()
            },
            w,
            cx,
        )
    });
    let mut ui = Controls { view, cx };
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| exercise(&mut ui, discard)));
    ui.cx.update(|window, _| window.remove_window());
    drop(ui.view);
    ui.cx.run_until_parked();
    app.quit();
    if let Err(failure) = result {
        std::panic::resume_unwind(failure);
    }
}

fn exercise(ui: &mut Controls<'_>, discard: bool) {
    ui.cx.simulate_resize(size(
        px(900. + layout::SIDEBAR_EXPANDED + layout::GUTTER),
        px(640. + 2. * layout::GUTTER),
    ));
    ui.pump();
    let mut targets = BTreeSet::new();
    let mut documents = BTreeSet::new();
    let mut previous = None;
    let mut last = 0;
    for n in 1..=4 {
        if n == 1 {
            ui.key("cmd-l");
        }
        let state = ui.state();
        assert_eq!(state["focus"], "address");
        assert_eq!(state["address"], "");
        assert_eq!(state["surface"], "start");
        ui.cx.simulate_input(PAGE);
        assert_eq!(ui.state()["address"], PAGE);
        if n == 4 {
            let (slot, original, closed) = previous.as_ref().unwrap();
            ui.wait_for_normal_stop(slot, *original, *closed);
            receipts(3);
        }
        ui.key("enter");
        if n == 4 {
            let state = ui.state();
            assert_eq!(
                state["surface"], "loading",
                "queued address returned to new-tab screen"
            );
            assert_eq!(state["address_view"]["pending"], PAGE);
            assert_eq!(state["address_view"]["text"], "");
            assert_eq!(state["address_view"]["covered"], true);
            ui.view.update(ui.cx, |s, _| {
                let e = s.engine();
                assert!(queued(e, e.browser().visible().unwrap(), PAGE));
            });
            receipts(3);
        }
        let (binding, slot, document) = ui.moving(&mut last, PAGE);
        assert!(targets.insert(binding.target) && documents.insert(document));
        if let Some((_, old, _)) = &previous {
            assert_eq!(binding.host == *old, n < 4);
        }
        receipts(n);
        if n == 3 && discard {
            reselect(ui, slot, binding, &mut targets, &mut documents, &mut last);
            return;
        }
        if n < 4 {
            let start = Instant::now();
            ui.key("cmd-w");
            previous = Some((slot, binding.host, start));
        }
    }
}

fn reselect(
    ui: &mut Controls<'_>,
    slot: SlotKey,
    owner: Binding,
    targets: &mut BTreeSet<u64>,
    documents: &mut BTreeSet<u32>,
    last: &mut u64,
) {
    let id = ui
        .view
        .update(ui.cx, |s, _| s.engine().browser().visible().unwrap());
    // Set up a hostless neighbour like the native start page. Cmd-T
    // would only edit the address until another navigation is submitted.
    let blank = ui
        .view
        .update(ui.cx, |s, _| s.engine_mut().new_tab(true).unwrap());
    ui.pump();
    let closed = Instant::now();
    ui.view.update(ui.cx, |s, _| {
        let b = s.engine_mut().browser_mut();
        assert_eq!(b.visible(), Some(blank));
        assert_ne!(blank, id);
        assert!(b.tab(blank).unwrap().binding.is_none());
        b.discard(id).unwrap();
        assert_eq!(b.tab(id).unwrap().resume_url(), Some(PAGE));
    });
    ui.wait_for_normal_stop(&slot, owner.host, closed);
    // Exercise the Engine commands before the next refresh can consume
    // Stopped. This tests the same-turn ordering, not keyboard latency.
    // The separate queue test drives Enter through the actual key binding.
    let burst = Instant::now();
    ui.view
        .update(ui.cx, |s, _| s.engine_mut().select(id).unwrap());
    ui.assert_pending_discard(id, PAGE, burst, "resume");
    ui.view.update(ui.cx, |s, _| {
        let e = s.engine_mut();
        e.edit_address(OTHER);
        e.submit_address().unwrap();
    });
    ui.assert_pending_discard(id, OTHER, burst, "replace");
    ui.view.update(ui.cx, |s, _| {
        let e = s.engine_mut();
        e.select(blank).unwrap();
        assert_eq!(e.browser().visible(), Some(blank));
        e.select(id).unwrap();
    });
    ui.assert_pending_discard(id, OTHER, burst, "return");
    receipts(3);
    ui.key("ctrl-tab");
    ui.key("cmd-w");
    ui.view.update(ui.cx, |s, _| {
        assert_eq!(s.engine().browser().visible(), Some(id))
    });
    let (fresh, new_slot, document) = ui.moving(last, OTHER);
    assert_ne!(fresh.host, owner.host);
    assert_eq!(new_slot, slot);
    assert!(targets.insert(fresh.target) && documents.insert(document));
    ui.view.update(ui.cx, |s, _| {
        let b = s.engine().browser();
        assert_eq!(b.visible(), Some(id));
        assert_eq!(b.session()["spaces"][0]["tabs"][0]["url"], OTHER);
    });
    receipts(3);
    let hits = crate::fixtures::requests()
        .iter()
        .filter(|r| format!("http://{}{}", r.host, r.path) == OTHER)
        .inspect(|r| assert_eq!(crate::fixtures::engine_of(&r.user_agent, &r.ch_ua), "gecko"))
        .count();
    assert_eq!(hits, 1);
}

impl Controls<'_> {
    fn assert_pending_discard(&mut self, id: TabId, url: &str, burst: Instant, step: &str) {
        let state = self.state();
        assert_eq!(state["surface"], "loading");
        assert_eq!(state["address_view"]["pending"], url);
        assert_eq!(state["address_view"]["text"], PAGE);
        assert_eq!(state["address_view"]["covered"], true);
        self.view.update(self.cx, |s, _| {
            let e = s.engine();
            let b = e.browser();
            let t = b.tab(id).unwrap();
            assert!(e.busy() && b.visible() == Some(id));
            assert!(
                t.loading && t.binding.is_none() && !t.accepts_input(),
                "missed {step} at {:?}, loading={} bound={}",
                burst.elapsed(),
                t.loading,
                t.binding.is_some()
            );
            assert!(b.shell().supervisor().slot(&t.slot).unwrap().reaping);
            assert_eq!(b.shell().waiting_for_host(id), Some(url));
            assert_eq!(t.resume_url(), Some(PAGE));
            let session = b.session();
            assert_eq!(session["spaces"][0]["tabs"].as_array().unwrap().len(), 1);
            assert_eq!(session["spaces"][0]["tabs"][0]["url"], PAGE);
        });
    }
}
