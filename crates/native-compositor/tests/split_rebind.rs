//! Two test producers in one shell, one compositor, two offscreen render targets.
//! Test the actual host loss and rebind path, without pretending to launch a browser.
mod support;

use native_compositor::scene::Scene;
use native_compositor::{Backend, Compositor, Config, Geometry, Image, Presented};
use native_engine::pin::{ProfileFiles, Variant};
use native_engine::schema::Presentation;
use native_engine::supervisor::write_pin;
use native_engine::{Command, HostSpec, SlotKey, SupervisorConfig};
use native_shell::{NavCause, Shell, ShellConfig, ShellEvent};
use serde_json::json;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use support::{backend, center, check, decode, fake_root, scratch, Seen, GEOMETRY};

#[derive(Default)]
struct Sample {
    // channel, target, frame, buffer as delivered to the backend
    key: Option<(u64, u64, u64, u32)>,
    image: Option<Image>,
}

struct Pair {
    panes: [Box<dyn Backend>; 2],
    samples: Rc<RefCell<[Sample; 2]>>,
}

impl Backend for Pair {
    fn name(&self) -> &'static str {
        "split-offscreen"
    }
    fn supports_split(&self) -> bool {
        true
    }
    fn commit(&mut self, _: u64, _: &Geometry, _: &Scene) {
        panic!("lost split");
    }
    fn commit_split(&mut self, txn: u64, left: (Geometry, &Scene), right: (Geometry, &Scene), origin: (u32, u32)) {
        assert_eq!(origin, (GEOMETRY.width + 6, 0));
        for (i, (g, scene)) in [left, right].into_iter().enumerate() {
            assert_eq!(g, GEOMETRY);
            self.panes[i].commit(txn, &g, scene);
            self.samples.borrow_mut()[i].key =
                scene.content.as_ref().map(|f| (f.channel, f.target, f.frame_id, f.buffer_id));
        }
    }
    fn poll(&mut self) -> Vec<Presented> {
        let [a, b] = self.panes.each_mut().map(|p| p.poll());
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(a[0].txn, b[0].txn);
        for (i, p) in self.panes.iter_mut().enumerate() {
            self.samples.borrow_mut()[i].image = p.readback();
        }
        b
    }
    fn in_use(&self, channel: u64, target: u64, buffer: u32) -> bool {
        self.panes.iter().any(|p| p.in_use(channel, target, buffer))
    }
    fn readback(&mut self) -> Option<Image> {
        None
    }
    fn reset(&mut self) {
        for p in &mut self.panes {
            p.reset();
        }
    }
}

fn configure(shell: &mut Shell, name: &str) -> SlotKey {
    let dir = scratch(name);
    let pin = dir.join("pin.json");
    write_pin(
        &pin,
        name,
        Variant::Test,
        "fake-1",
        &[fake_root().to_owned()],
        (0, "axio-fake-host"),
        &["--scenario", "good", "--engine", name, "--presentation", "frames", "--heartbeat-ms", "100"],
        &[],
        &ProfileFiles { remove: vec![], write: Default::default() },
    )
    .unwrap();
    let slot = SlotKey { engine: name.into(), identity: 1 };
    shell.configure_slot(
        slot.clone(),
        HostSpec {
            pin,
            profile: dir.join("profile"),
            require_sandbox: false,
            presentation: Presentation::Frames,
            log: Some(dir.join("host.log")),
        },
    );
    slot
}

#[test]
fn split_rebind_drops_only_the_ended_channel() {
    // Exercise both the focused report and the non-focused report.
    for focus in [0, 1] {
        rebind(focus);
    }
}

fn rebind(focus: usize) {
    let mut shell = Shell::new(ShellConfig {
        supervisor: SupervisorConfig {
            allow_test_hosts: true,
            surface_channels: true,
            tree: native_engine::TreePolicy::Cgroup,
            confine: native_engine::Confine::Best,
            ..Default::default()
        },
        ..Default::default()
    });
    let slots = ["fake", "fake2"].map(|name| configure(&mut shell, name));
    let samples = Rc::new(RefCell::new([Sample::default(), Sample::default()]));
    let pair = Pair { panes: [backend(), backend()], samples: samples.clone() };
    let geometry = Geometry { width: 2 * GEOMETRY.width + 6, ..GEOMETRY };
    let mut c = Compositor::new(Box::new(pair), Config { geometry, ..Default::default() }, &mut shell);
    let urls = ["https://a.test/", "https://b.test/"];
    let tabs = [0, 1].map(|i| shell.open_tab(slots[i].clone(), urls[i], NavCause::User, true).unwrap());
    c.show_pair(tabs, tabs[focus], 50, false);
    let end = Instant::now() + Duration::from_secs(12);
    let mut before: Option<[(u64, u64, u64, u32); 2]> = None;
    let mut failed = false;
    let mut ended = false;
    let mut covered = 0;
    let mut peer_navigating = false;
    let mut requested = false;
    let mut rebound = false;
    let mut refreshes = 0;
    loop {
        assert!(
            Instant::now() < end,
            "stalled after {refreshes} frames: failed={failed} ended={ended} covered={covered} rebound={rebound} {:?}",
            c.last_report()
        );
        for event in c.frame(&mut shell) {
            match event {
                ShellEvent::HostFailed { slot, .. } => {
                    assert_eq!(slot, slots[0]);
                    assert!(!failed);
                    failed = true;
                }
                ShellEvent::HostEnded { slot, left } => {
                    assert_eq!(slot, slots[0]);
                    assert!(left.is_none());
                    ended = true;
                }
                _ => {}
            }
        }
        refreshes += 1;
        let mut reports = [c.last_report().unwrap(), c.other_report().unwrap()];
        assert_eq!(reports[0].selected, Some(tabs[focus]));
        reports.swap(0, focus);
        let views = samples.borrow();
        for i in 0..2 {
            let report = reports[i];
            assert_eq!(report.selected, Some(tabs[i]));
            let tab = shell.tab(tabs[i]).unwrap();
            let image = views[i].image.as_ref().unwrap();
            let (tag, frames, cover) = decode(image);
            if let Some((host, target, _, _)) = views[i].key {
                let binding = tab.binding.unwrap();
                assert_eq!((host, target), (binding.host.0, binding.target));
            }
            if !report.covered {
                assert!(!frames.is_empty());
                assert!(views[i].key.is_some());
            }
            check(
                &Seen {
                    report: report.clone(),
                    tag,
                    frames,
                    cover,
                    center: center(image),
                    url: tab.nav.url().into(),
                    origin: tab.nav.origin().into(),
                    target: tab.binding.map(|b| b.target),
                    committed: tab.nav.host_generation(),
                },
                true,
            );
        }
        let visible = reports.map(|r| !r.covered);
        if let Some([old, peer]) = before {
            let binding = shell.tab(tabs[1]).unwrap().binding.unwrap();
            assert_eq!((binding.host.0, binding.target), (peer.0, peer.1));
            if !peer_navigating || requested {
                assert!(visible[1]);
            }
            if failed {
                if let Some(new) = views[0].key {
                    assert!(requested);
                    assert_ne!(new.0, old.0);
                    assert_ne!(new.1, old.1);
                    assert_ne!(new.1 % 6, old.1 % 6, "test pixels must distinguish old and new targets");
                }
                if !visible[0] {
                    covered += 1;
                }
                if !requested {
                    // An exit with no named cause requires explicit reload. Keep the
                    // failed pane covered while the other one navigates independently.
                    assert!(!visible[0]);
                    assert!(views[0].key.is_none());
                    assert!(shell.tab(tabs[0]).unwrap().binding.is_none());
                    assert_eq!(reports[0].address, urls[0]);
                    if ended && !peer_navigating {
                        peer_navigating = true;
                        shell.navigate(tabs[1], "https://c.test/", NavCause::User).unwrap();
                    } else if peer_navigating && visible[1] && reports[1].address == "https://c.test/" {
                        assert_eq!(shell.tab(tabs[1]).unwrap().nav.host_generation(), 2);
                        shell.reload(tabs[0], NavCause::User).unwrap();
                        requested = true;
                    }
                } else if visible[0] {
                    assert!(ended && covered > 0);
                    let new = views[0].key.unwrap();
                    assert_eq!(reports[0].address, urls[0]);
                    assert_eq!(reports[1].address, "https://c.test/");
                    if rebound {
                        eprintln!("focus={focus} split rebind {old:?} -> {new:?}, {covered} covered of {refreshes} transactions, peer {peer:?}");
                        break;
                    }
                    // A late report from the previous host must not change either pane.
                    shell.content_frame(old.1, 1);
                    rebound = true;
                }
            }
        } else if visible == [true, true] {
            let keys = [0, 1].map(|i| views[i].key.unwrap());
            assert_ne!(keys[0].0, keys[1].0);
            before = Some(keys);
            shell.test_command(tabs[0], Command::Test(json!({"exit":0})));
        }
        shell.wait(Duration::from_millis(10));
    }
    assert!(c.errors().is_empty(), "{:?}", c.errors());
}
