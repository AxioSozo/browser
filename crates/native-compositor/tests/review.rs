//! Regression tests of the M1 compositor security review
//! (`docs/native/reviews/m1-compositor-security.md`, review of `9ca210f5b`).
//!
//! `rvN_*` is finding N, taken over from the review's probes (adapted where the fix
//! changes what is expected; each says how). `rule_*` tests are finding 6: one test per
//! rule of the review's mutation run (`mutants.py`), each failing when that rule alone is
//! removed. `rv0_*` are the review's checks that held, taken over as they are.

mod support;

use std::time::{Duration, Instant};

use native_compositor::input::Routed;
use native_compositor::scene::Scene;
use native_compositor::{Compositor, Config};
use native_engine::schema::Presentation;
use native_shell::{NavCause, Panel, ShellEvent, TabId};
use native_surface::state::{Action, Damage, Generation};
use native_surface::wire::{Key, KeyKind, Rect, Role};
use serde_json::json;
use std::cell::RefCell;
use std::rc::Rc;
use support::*;

fn key() -> Key {
    Key {
        target: 0,
        input_seq: 0,
        document_generation: 0,
        timestamp_ns: 0,
        modifiers: 0,
        code: 0x07_0004,
        native_code: 0,
        kind: KeyKind::Down,
        text: vec![],
    }
}

/// A Present the receiver never decided (for `Compositor::inject`).
fn present(target: u64, role: Role, frame_id: u64, buffer_id: u32, generation: Generation) -> Action {
    let side = GEOMETRY.content();
    Action::Present {
        target,
        role,
        frame_id,
        buffer_id,
        identity: 1,
        generation,
        origin: 1,
        input_seq: 0,
        config_seq: 1,
        content_size: (side.width, side.height),
        logical_size: (side.width, side.height),
        scale_120: 120,
        popup_position: (0, 0),
        clip: Rect { x: 0, y: 0, width: side.width as i32, height: side.height as i32 },
        damage: Damage::Full,
    }
}

/// Finding 1. Contract §17a: a shell whose self-test of the remote-layer API fails MUST NOT
/// start the engine (`private_api_missing`). The tab gets its panel from the shell's own
/// record: no host, no `create`, no `commit_ack`, no `cover off`; covered, no input; the
/// screen and the record agree. (Probe: the same checks, plus the record's.)
#[test]
fn rv1_a_failed_remote_layer_self_test_keeps_the_engine_from_starting() {
    let (mut f, _) = remote_fx(Err("private_api_missing: probe".into()), &[], None);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    f.run_for(Duration::from_millis(700));
    // The user's reload is refused the same way.
    assert!(f.shell.reload(tab, NavCause::User).is_err());
    f.run_for(Duration::from_millis(100));
    let names = f.names();
    let panel = f.frames.iter().all(|s| s.report.covered && s.report.remote.is_none());
    let t = f.tab(tab);
    eprintln!(
        "rv1: under the panel in all {} refreshes: {panel}; host read {names:?}; hosts {:?}; panel {:?}; covered {}; input {}",
        f.frames.len(),
        f.shell.supervisor().hosts(),
        t.panel,
        t.cover.covered(),
        t.accepts_input()
    );
    assert!(panel, "the panel itself must hold");
    assert!(names.is_empty() && f.shell.supervisor().hosts().is_empty(), "an engine was started: {names:?}");
    assert_eq!(t.panel, Some(Panel::HostFailed("private_api_missing".into())));
    assert!(t.cover.covered() && !t.accepts_input() && t.binding.is_none());
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::Uncovered { .. })));
}

/// Finding 2 (Linux; needs the shm path). Contract §6.2: a buffer the host removed is gone,
/// and nothing forbids registering the same id again (`duplicate_buffer` only refuses an id
/// that is still registered; the receiver accepts the second BUFFER_ADD).
///
/// The receive thread puts a registered buffer into the compositor's map at once, but the
/// removal travels as an action that the compositor applies at its next refresh. A host
/// that sends BUFFER_REMOVE and BUFFER_ADD for the same id within one refresh therefore
/// has its new buffer deleted by the old removal. The receiver still counts it as
/// registered; every frame painted into it is accepted, never shown and never reported.
///
/// The producer is this test binary, run as the host by the fake host's `--bridge`.
#[cfg(target_os = "linux")]
#[test]
fn rv2_a_buffer_id_registered_again_within_one_refresh_still_shows_its_frames() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("axio-rv2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wrapper = dir.join("producer.sh");
    let exe = std::env::current_exe().unwrap();
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec \"{}\" rv2_producer_process --exact --ignored --nocapture --test-threads=1\n",
            exe.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut f = fx_bridge(&wrapper, &[("RV_PRODUCER", "1")]);
    let tab = f.shell.open_tab(slot(), "https://gen1.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    f.until_for(10, |f| (f.tab(tab).nav.host_generation() == 1 && !f.tab(tab).cover.covered()).then_some(()));
    f.run_for(Duration::from_millis(100));
    let first = f.frames.last().unwrap().center;
    let mut after = Vec::new();
    for step in ["painted_b", "painted_d", "painted_c"] {
        f.until_for(10, |f| f.log().iter().any(|l| l["producer"]["step"] == step).then_some(()));
        f.run_for(Duration::from_millis(300));
        let last = f.frames.last().unwrap();
        after.push((step, last.center, last.report.covered, last.report.content.map(|(_, id, _)| id)));
    }
    let stats = f.c.stats().clone();
    eprintln!(
        "rv2: first frame {first:#010x} (expect {:#010x}); after each step (step, centre pixel, covered, frame in scene): {after:x?}; \
         expected centres b {:#010x} d {:#010x} c {:#010x}; presents {}, channel failures {:?}, errors {:?}",
        producer::A,
        producer::B,
        producer::D,
        producer::C,
        stats.presents,
        stats.channel_failures,
        f.c.errors()
    );
    assert_eq!(first, producer::A, "the first frame did not show");
    assert_eq!(after[2].1, producer::C, "a buffer under a new id must show (the channel is alive)");
    assert!(
        after[0].1 == producer::B && after[1].1 == producer::D,
        "a frame in a buffer registered again under its old id never reached the window: {after:x?}"
    );
}

/// The host side of rv2 (runs only when the bridge script starts this binary with
/// `RV_PRODUCER=1`): surface channel at fd 3, token and identity on stdin, `commit` and
/// `first_paint` lines on stdout.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "the producer process of rv2 (started by the bridge script)"]
fn rv2_producer_process() {
    if std::env::var("RV_PRODUCER").as_deref() == Ok("1") {
        producer::run();
    }
}

#[cfg(target_os = "linux")]
mod producer {
    use std::io::{BufRead, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    use native_surface::fd;
    use native_surface::wire::{self, *};

    pub const A: u32 = 0xFF00_A000;
    pub const B: u32 = 0xFFA0_A000;
    pub const C: u32 = 0xFF80_5000;
    pub const D: u32 = 0xFF00_5080;

    struct Pixels {
        fd: OwnedFd,
        map: fd::WriteMapping,
        stride: u32,
        height: u32,
    }

    impl Pixels {
        fn new(width: u32, height: u32) -> Pixels {
            let stride = width * 4;
            let size = stride as usize * height as usize;
            let fd = fd::memfd("axio-rv2", size, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW).expect("memfd");
            let map = fd::WriteMapping::new(fd.as_raw_fd(), size).expect("mmap");
            Pixels { fd, map, stride, height }
        }
        fn fill(&self, pixel: u32) {
            let pair = pixel as u64 | (pixel as u64) << 32;
            for i in 0..self.stride as usize / 8 * self.height as usize {
                self.map.write_u64(i * 8, pair);
            }
        }
    }

    struct Host {
        socket: OwnedFd,
        shell: u32,
        seq: u64,
        frame_id: u64,
        identity: u32,
        config: Option<TargetConfig>,
        beat: (u64, Instant),
        closed: bool,
    }

    fn say(value: serde_json::Value) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    }

    impl Host {
        fn send(&mut self, msg: &Msg, fds: &[i32]) {
            self.seq += 1;
            let encoded = wire::encode(self.seq, msg).expect("encode");
            fd::send_timeout(self.socket.as_raw_fd(), encoded.as_bytes(), fds, 1000).expect("send");
        }

        /// Reads the shell for `time`, keeping the latest config and the heartbeat going.
        fn pump(&mut self, time: Duration) {
            let end = Instant::now() + time;
            while Instant::now() < end && !self.closed {
                match fd::receive(self.socket.as_raw_fd(), self.shell, Direction::ShellToHost, true) {
                    fd::Received::Message { envelope, .. } => {
                        if let Msg::TargetConfig(config) = envelope.msg {
                            self.config = Some(config);
                        }
                        continue;
                    }
                    fd::Received::Closed | fd::Received::Fatal(_) => self.closed = true,
                    fd::Received::Ignored(_) | fd::Received::WouldBlock => {}
                }
                if self.seq > 0 && self.beat.1.elapsed() > Duration::from_millis(400) {
                    self.beat = (self.beat.0 + 1, Instant::now());
                    let beat = Heartbeat { sequence: self.beat.0, host_time_ns: self.beat.0 };
                    self.send(&Msg::Heartbeat(beat), &[]);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn size(&self) -> (u32, u32) {
            let c = self.config.as_ref().unwrap();
            let physical = |v: u32| (v as u64 * c.scale_120 as u64).div_ceil(120) as u32;
            (physical(c.logical_width), physical(c.logical_height))
        }

        fn add(&mut self, buffer_id: u32) -> Pixels {
            let (target, (w, h)) = (self.config.as_ref().unwrap().target, self.size());
            let pixels = Pixels::new(w, h);
            let mut planes = [Plane::default(); MAX_PLANES];
            planes[0] = Plane { offset: 0, stride: pixels.stride };
            let add = BufferAdd {
                target,
                total_bytes: pixels.stride as u64 * h as u64,
                modifier: MODIFIER_LINEAR,
                buffer_id,
                width: w,
                height: h,
                fourcc: FOURCC_ARGB8888,
                role: Role::Content,
                storage: Storage::Shm,
                plane_count: 1,
                color: ColorSpace::Srgb,
                alpha: AlphaMode::Opaque,
                planes,
            };
            self.send(&Msg::BufferAdd(add), &[pixels.fd.as_raw_fd()]);
            pixels
        }

        fn paint(&mut self, buffer_id: u32, pixels: &Pixels, colour: u32) {
            pixels.fill(colour);
            let c = self.config.clone().unwrap();
            let (w, h) = self.size();
            self.frame_id += 1;
            let frame = Frame {
                target: c.target,
                frame_id: self.frame_id,
                document_generation: 1,
                navigation_generation: 1,
                begin_frame_seq: 0,
                input_seq: 0,
                paint_time_ns: self.frame_id,
                send_time_ns: self.frame_id,
                identity: self.identity,
                buffer_id,
                config_seq: c.config_seq,
                role: Role::Content,
                flags: FRAME_OPAQUE,
                content_width: w,
                content_height: h,
                logical_width: c.logical_width,
                logical_height: c.logical_height,
                scale_120: c.scale_120,
                popup_x: 0,
                popup_y: 0,
                damage: Vec::new(),
            };
            self.send(&Msg::Frame(frame), &[]);
        }
    }

    pub fn run() {
        // The test harness has written "test ... " without a newline: end that line, so
        // the bridge reads ours as lines of their own.
        println!();
        let mut lines = std::io::stdin().lock().lines().map_while(|line| line.ok());
        let token_hex = lines.next().expect("token");
        let identity: u32 =
            lines.next().and_then(|l| l.split(' ').next().and_then(|v| v.parse().ok())).expect("identity");
        let mut token = [0u8; 32];
        for (i, byte) in token.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&token_hex[i * 2..i * 2 + 2], 16).expect("hex");
        }
        let socket = fd::adopt_inherited(3).expect("the surface channel at fd 3");
        let mut host = Host {
            socket,
            shell: std::os::unix::process::parent_id(),
            seq: 0,
            frame_id: 0,
            identity,
            config: None,
            beat: (0, Instant::now()),
            closed: false,
        };
        let connect = Connect {
            token,
            host_pid: std::process::id(),
            version_major: VERSION_MAJOR,
            version_minor: VERSION_MINOR,
            capabilities: 0,
        };
        host.send(&Msg::Connect(connect), &[]);
        let end = Instant::now() + Duration::from_secs(5);
        while host.config.is_none() && Instant::now() < end {
            host.pump(Duration::from_millis(5));
        }
        let target = host.config.as_ref().expect("a TARGET_CONFIG").target;
        let one = host.add(1);
        let two = host.add(2);
        let three = host.add(3);
        say(serde_json::json!({"event": "commit", "target": target, "gen": 1}));
        host.pump(Duration::from_millis(60));
        host.paint(1, &one, A);
        say(serde_json::json!({"event": "first_paint", "target": target, "gen": 1}));
        host.pump(Duration::from_millis(500));

        // Buffers 2 and 3 were never in a frame. An honest host reallocates them (a resize
        // that settled) and keeps its ids: remove, then add, with nothing in between.
        drop((two, three));
        host.send(&Msg::BufferRemove(BufferRemove { target, buffer_id: 2 }), &[]);
        let two = host.add(2);
        host.send(&Msg::BufferRemove(BufferRemove { target, buffer_id: 3 }), &[]);
        let three = host.add(3);
        host.pump(Duration::from_millis(60));
        host.paint(2, &two, B);
        say(serde_json::json!({"event": "rv", "step": "painted_b"}));
        host.pump(Duration::from_millis(500));
        host.paint(3, &three, D);
        say(serde_json::json!({"event": "rv", "step": "painted_d"}));
        host.pump(Duration::from_millis(500));
        // A buffer under an id never used before: this one shows.
        let four = host.add(4);
        host.pump(Duration::from_millis(60));
        host.paint(4, &four, C);
        say(serde_json::json!({"event": "rv", "step": "painted_c"}));
        let end = Instant::now() + Duration::from_secs(20);
        while !host.closed && Instant::now() < end {
            host.pump(Duration::from_millis(50));
        }
    }
}

/// Finding 3. Contract §17a: a target gets one layer id, once (`duplicate_layer`), and the
/// id is the binding's. A second `layer` ends the host; the tab's next host starts covered
/// and stays covered until it publishes its own layer, and the dead host's id never shows
/// again. (Probe: it expected the first id to stay after a second `layer`; the fix ends the
/// host instead, as the contract's validator does, so the second id is what must never
/// show. It also expected the new host to uncover without a `layer`; now it must not.)
#[test]
fn rv3_the_remote_layer_in_the_scene_belongs_to_the_tabs_current_binding() {
    let (mut f, _) = remote_fx(Ok(()), &["--layer", "manual"], None);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    f.until(|f| (f.tab(tab).nav.host_generation() == 1 && f.tab(tab).cover.painted()).then_some(()));
    // Painted, no layer yet: covered.
    f.run_for(Duration::from_millis(200));
    assert!(f.tab(tab).cover.covered() && f.frames.last().unwrap().report.covered);
    f.layer(tab, 0x1111);
    f.until(|f| f.frames.last().is_some_and(|s| !s.report.covered && s.report.remote == Some(0x1111)).then_some(()));

    // A second id for the same target, while it is uncovered: the host is ended.
    f.layer(tab, 0x2222);
    let reason = f.until(|f| {
        f.seen.iter().find_map(|e| match e {
            ShellEvent::HostFailed { reason, .. } => Some(reason.clone()),
            _ => None,
        })
    });
    assert_eq!(reason, "duplicate_layer");
    let old = f.frames.iter().rev().find_map(|s| s.target).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while f.tab(tab).binding.is_none_or(|b| b.target == old) {
        assert!(Instant::now() < end, "never rebound: {:?}", f.seen);
        if f.tab(tab).binding.is_none() {
            let _ = f.shell.reload(tab, NavCause::User);
        }
        f.run_for(Duration::from_millis(20));
    }
    let new = f.target(tab);
    f.until(|f| (f.tab(tab).nav.host_generation() == 1 && f.tab(tab).cover.painted()).then_some(()));
    let mark = f.frames.len();
    f.run_for(Duration::from_millis(300));
    let last = f.frames.last().unwrap().clone();
    eprintln!(
        "rv3: target {old} -> {new} (no `layer` yet): covered {} remote {:x?}; tab.layer {:x?}",
        last.report.covered,
        last.report.remote,
        f.tab(tab).layer.as_ref().map(|l| l.context_id)
    );
    assert!(f.tab(tab).layer.is_none() && f.tab(tab).cover.covered());
    assert!(f.frames[mark..].iter().all(|s| s.report.covered && s.report.remote.is_none()));
    f.layer(tab, 0x3333);
    f.until(|f| f.frames.last().is_some_and(|s| !s.report.covered && s.report.remote == Some(0x3333)).then_some(()));
    assert!(!f.frames.iter().any(|s| s.report.remote == Some(0x2222)), "the second id was shown");
    assert!(!f.frames.iter().any(|s| s.target == Some(new) && s.report.remote == Some(0x1111)), "the dead host's id");
}

/// Finding 4. Contract §16: input goes only to the document on screen. After a switch the
/// window shows the old tab until the next refresh; input is dropped until then, and goes
/// to the new tab from the refresh that shows it.
#[test]
fn rv4_a_key_goes_to_the_tab_the_window_shows() {
    let mut f = fx();
    let a = f.open("https://a.test/", true);
    f.shown(a);
    let b = f.open("https://b.test/", false);
    f.c.select(&mut f.shell, b);
    f.shown(b);
    f.c.select(&mut f.shell, a);
    f.shown(a);
    let (ta, tb) = (f.target(a), f.target(b));
    // The user switches to B. No refresh has run: the window still shows A.
    f.c.select(&mut f.shell, b);
    let on_screen = f.c.last_report().unwrap().clone();
    let routed = f.c.key(&f.shell, key());
    eprintln!(
        "rv4: window shows tab {:?} (target {ta}); key routed: {routed:?} (b is target {tb})",
        on_screen.selected
    );
    assert_eq!(on_screen.selected, Some(a));
    assert_eq!(routed, Routed::Dropped("not_on_screen"));
    f.step();
    match f.c.key(&f.shell, key()) {
        Routed::Page { target, .. } => assert_eq!(target, tb),
        other => panic!("{other:?}"),
    }
}

/// Finding 5. The address line is the record: the secure mark is `nav.secure()`, the text
/// is the committed origin's host (nothing a page chose), and a long host keeps its right
/// end, the registrable domain.
#[test]
fn rv5_the_address_line_shows_the_records_secure_state_and_tells_two_hosts_apart() {
    use native_compositor::scene::{Chrome, Geometry, ADDRESS_X};
    let (mut f, commits) = spy_fx(Presentation::Frames, &[], Err("no remote layer".into()), None);
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let target = f.target(tab);
    let before = (f.tab(tab).nav.secure(), commits.borrow().last().unwrap().4);
    f.raw(tab, json!({"event": "security", "target": target, "gen": 1, "secure_content": false}));
    f.until(|f| (!f.tab(tab).nav.secure()).then_some(()));
    f.run_for(Duration::from_millis(100));
    let after = (f.tab(tab).nav.secure(), commits.borrow().last().unwrap().4);
    eprintln!("rv5: (record secure, address line marked secure) before {before:?}, after {after:?}");

    let geometry = Geometry { width: 900, height: 600, scale_120: 120 };
    let pad = "a".repeat(60);
    let lead = format!("https://accounts.bank.test.{pad}.{pad}");
    let draw = |address: &str, origin: &str| {
        let chrome = Chrome { address: address.to_owned(), origin: origin.to_owned(), secure: true };
        let canvas = native_compositor::soft::chrome_canvas(&geometry, &chrome);
        let from = geometry.physical(ADDRESS_X) as usize;
        let width = canvas.width as usize;
        canvas.pixels.chunks(width).flat_map(|row| row[from..].to_vec()).collect::<Vec<u32>>()
    };
    let host = |end: &str| draw(&format!("{lead}.{end}/"), &format!("{lead}.{end}"));
    let same = host("evil.test") == host("bank.test");
    // A path the page chose is not drawn: it cannot pose as a host.
    let path =
        draw("https://evil.test/.bank.test", "https://evil.test") == draw("https://evil.test/", "https://evil.test");
    let text = native_compositor::soft::address_text(
        &Chrome { address: format!("{lead}.evil.test/"), origin: format!("{lead}.evil.test"), secure: true },
        40,
    );
    eprintln!("rv5: two long hosts drawn alike: {same}; at 40 characters: {text:?}; path drawn: {}", !path);
    assert_eq!(before, (true, true));
    assert_eq!(after, (false, false), "address line marked secure for a document the record holds as not secure");
    assert!(!same && text.ends_with(".evil.test") && text.chars().count() <= 40);
    assert!(path, "a path was drawn in the address line");
}

/// A painted document whose frame never came, under a shell told that a frame of it was
/// shown although none was (a bug outside the compositor): the shell's cover lifts.
fn shell_lifted_without_a_frame(f: &mut Fx) -> TabId {
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    f.surface(tab, json!({"frames": false}));
    f.shell.navigate(tab, "https://b.test/", NavCause::User).unwrap();
    f.until(|f| (f.tab(tab).nav.host_generation() == 2 && f.tab(tab).cover.painted()).then_some(()));
    let target = f.target(tab);
    f.shell.content_frame(target, 2);
    f.run_for(Duration::from_millis(100));
    assert!(!f.tab(tab).cover.covered(), "the premise: the shell's cover lifted");
    tab
}

/// Rule m3: the compositor keeps the cover until a frame of the committed document of this
/// binding was presented and the receiver lifted its cover, whatever the shell's cover says.
#[test]
fn rule_the_compositor_keeps_its_own_cover_until_its_frame_was_presented() {
    let mut f = fx();
    let tab = shell_lifted_without_a_frame(&mut f);
    let last = f.frames.last().unwrap();
    assert!(last.report.covered && last.report.content.is_none(), "{last:?}");
    assert!(!f.tab(tab).cover.covered());
}

/// Rule m9: input waits for the receiver's gate (a frame of the committed document
/// displayed), whatever the shell's cover says.
#[test]
fn rule_input_waits_for_the_receivers_gate() {
    let mut f = fx();
    let _tab = shell_lifted_without_a_frame(&mut f);
    assert_eq!(f.c.key(&f.shell, key()), Routed::Dropped("not_displayed"));
}

/// Rule m8: input waits for `Tab::accepts_input` (here: a hung content process), whatever
/// the receiver's gate says.
#[test]
fn rule_input_waits_for_the_shells_gate() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    assert!(matches!(f.c.key(&f.shell, key()), Routed::Page { .. }));
    let target = f.target(tab);
    f.raw(tab, json!({"event": "content_hang", "target": target, "gen": 1, "responsive": false}));
    f.until(|f| f.tab(tab).hung.then_some(()));
    f.step();
    assert_eq!(f.c.key(&f.shell, key()), Routed::Dropped("tab_not_accepting"));
}

/// Rule m1: a content frame of another generation never enters the scene, even when the
/// receiver presents it.
#[test]
fn rule_a_content_frame_of_another_generation_never_enters_the_scene() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let target = f.target(tab);
    let buffer = f.frames.last().unwrap().report.content_buffer.expect("a frame on screen");
    for generation in [(9, 9), (0, 0), (1, 2)] {
        f.c.inject(target, vec![present(target, Role::Content, 1 << 40, buffer, generation)]);
        // `check` fails a refresh with a frame of another generation in its scene.
        f.run_for(Duration::from_millis(60));
        assert!(f.frames.last().unwrap().report.content.is_none_or(|(_, _, g)| g == (1, 1)));
    }
    assert!(f.c.stats().withheld > 0);
}

/// Rule m7: a popup of another generation never enters the scene, even over a content
/// frame that does.
#[test]
fn rule_a_popup_of_another_generation_never_enters_the_scene() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let target = f.target(tab);
    let buffer = f.frames.last().unwrap().report.content_buffer.expect("a frame on screen");
    f.c.inject(target, vec![present(target, Role::Popup, 1 << 40, buffer, (9, 9))]);
    f.run_for(Duration::from_millis(100));
    let last = f.frames.last().unwrap();
    assert!(last.report.content.is_some() && last.report.popup.is_none(), "{last:?}");
}

/// Rule m4: the shell hears `content_frame` only for a frame of the generation the
/// receiver committed; a frame the compositor showed for any other does not lift a cover.
#[test]
fn rule_content_frame_is_reported_only_for_the_receivers_committed_generation() {
    let mut f = fx();
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let target = f.target(tab);
    f.surface(tab, json!({"frames": false}));
    f.shell.navigate(tab, "https://b.test/", NavCause::User).unwrap();
    f.until(|f| (f.tab(tab).nav.host_generation() == 2 && f.tab(tab).cover.painted()).then_some(()));
    f.step();
    // The compositor's record of the receiver's commit says another generation.
    f.c.inject(target, vec![Action::Navigate { target, generation: (9, 9), origin: 1 }]);
    f.surface(tab, json!({"frames": true, "paint": {"target": target, "gen": 2, "count": 1}}));
    f.run_for(Duration::from_millis(400));
    assert!(f.frames.iter().any(|s| s.report.content.is_some_and(|(_, _, g)| g == (2, 2))), "the frame was shown");
    assert!(f.tab(tab).cover.covered(), "content_frame reported for a generation the receiver did not commit");
}

/// Rule m10: a frame is released only after a transaction without it was presented: on a
/// display that reports presentation late, never while a transaction that shows it may
/// still be on screen.
#[test]
fn rule_a_frame_is_released_only_after_it_left_the_screen() {
    let (mut f, scenes) = slow_display_fx(3);
    let tab = f.open("https://a.test/", true);
    f.shown(tab);
    let target = f.target(tab);
    f.surface(tab, json!({"paint": {"target": target, "gen": 1, "count": 60}}));
    f.until(|f| (f.c.stats().released.len() >= 30).then_some(()));
    let scenes = scenes.borrow();
    let early: Vec<_> =
        f.c.stats()
            .released
            .iter()
            .filter(|(t, id, upto)| scenes.iter().any(|(txn, frames)| txn >= upto && frames.contains(&(*t, *id))))
            .copied()
            .collect();
    assert!(early.is_empty(), "released while a transaction showing them was not yet replaced on screen: {early:?}");
}

/// Rule m14: a compositor whose remote-layer self-test failed covers every remote-layer tab
/// itself, also one bound before it started (a compositor started again after a recovery).
#[test]
fn rule_a_failed_self_test_covers_remote_layer_tabs_in_the_compositor_itself() {
    let (mut f, _) = remote_fx(Ok(()), &[], None);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    f.until(|f| f.frames.last().is_some_and(|s| !s.report.covered && s.report.remote.is_some()).then_some(()));
    let spy = Spy::new(Err("private_api_missing: lost".into()), Rc::default(), None, 0, Rc::default());
    f.c = Compositor::new(Box::new(spy), Config { geometry: GEOMETRY, ..Config::default() }, &mut f.shell);
    f.c.select(&mut f.shell, tab);
    let mark = f.frames.len();
    f.run_for(Duration::from_millis(200));
    assert!(f.frames[mark..].iter().all(|s| s.report.covered && s.report.remote.is_none()));
}

/// Rule m17: a remote-layer cover does not lift while its `commit_ack` waits for the
/// compositor, whatever the paint and the hold say.
#[test]
fn rule_a_remote_layer_cover_waits_for_its_commit_ack() {
    let (mut f, _) = remote_fx(Ok(()), &[], None);
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    let end = Instant::now() + Duration::from_secs(5);
    while !(f.tab(tab).cover.painted() && f.tab(tab).layer.is_some()) {
        assert!(Instant::now() < end, "no paint");
        f.shell_only(Duration::from_millis(5));
    }
    // Many holds long, the shell alone: no ack has gone out, so the cover stays.
    f.shell_only(Duration::from_millis(300));
    let names = f.names();
    assert!(f.tab(tab).cover.covered(), "lifted with commit_ack pending: {names:?}");
    assert!(!f.commands().iter().any(|c| c["cmd"] == "cover" && c["on"] == false), "{names:?}");
    f.until(|f| f.frames.last().is_some_and(|s| !s.report.covered).then_some(()));
}

fn threads() -> usize {
    if cfg!(target_os = "linux") {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        status.lines().find_map(|l| l.strip_prefix("Threads:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    } else {
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("ps").args(["-M", "-p", &pid]).output().expect("ps");
        String::from_utf8_lossy(&out.stdout).lines().count().saturating_sub(1)
    }
}

/// The surface services of this user that launchd still lists (macOS; 0 elsewhere).
fn services() -> usize {
    if !cfg!(target_os = "macos") {
        return 0;
    }
    let uid = String::from_utf8_lossy(&std::process::Command::new("id").arg("-u").output().expect("id").stdout)
        .trim()
        .to_owned();
    let out =
        std::process::Command::new("launchctl").args(["print", &format!("gui/{uid}")]).output().expect("launchctl");
    let pid = format!("{}", std::process::id());
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    // Lines naming a surface service; those of other shells on the machine are counted too,
    // so the probe reports the difference.
    let _ = pid;
    text.lines().filter(|l| l.contains("dev.axiosozo.surface2.")).count()
}

/// Finding 7. Contract §3.1 step 4: the shell accepts exactly one CONNECT within 5 s, and
/// "a failure at any step closes the channel: the port and the receiver fail together".
/// `channel.rs`: the port "is dropped ... after the join, with the channel".
///
/// A host that never connects fails its receiver at the deadline (`connect_timeout`), on
/// the compositor's thread. On Linux the receive thread sees the failure and ends. On
/// macOS it only ends when the port closes, and nothing closes it: the thread keeps
/// reading, and the service name stays registered with launchd for the life of the shell.
#[test]
fn rv7_a_host_that_never_connects_leaves_no_thread_and_no_service_behind() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("axio-rv7-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let quiet = dir.join("quiet-host.sh");
    // Reads nothing, connects to nothing, lives until it is killed.
    std::fs::write(&quiet, "#!/bin/sh\nexec sleep 600\n").unwrap();
    std::fs::set_permissions(&quiet, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut f = fx_quiet(&quiet);
    f.run_for(Duration::from_millis(50));
    let before = (threads(), services());
    let rounds = 3;
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    for round in 1..=rounds {
        f.until_for(12, |f| {
            (f.seen.iter().filter(|e| matches!(e, ShellEvent::HostFailed { .. })).count() >= round).then_some(())
        });
        // The user's reload starts the engine again once the old host is reaped.
        if round < rounds {
            let end = Instant::now() + Duration::from_secs(10);
            while f.shell.reload(tab, NavCause::User).is_err() || f.tab(tab).binding.is_none() {
                assert!(Instant::now() < end, "never started again: {:?}", f.seen);
                f.run_for(Duration::from_millis(20));
            }
        }
    }
    let failures = f.c.stats().channel_failures.clone();
    f.run_for(Duration::from_millis(1500));
    let after = (threads(), services());
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!(
        "rv7: {rounds} hosts that never connected, channel failures {failures:?}; threads before {} after {};          surface services listed by launchd before {} after {}",
        before.0, after.0, before.1, after.1
    );
    assert!(failures.iter().all(|(_, reason)| reason == "connect_timeout") && failures.len() == rounds, "{failures:?}");
    assert!(
        after.0 <= before.0 && after.1 <= before.1,
        "each host that never connected left a receive thread behind (threads {} -> {}) and its service registered ({} -> {})",
        before.0,
        after.0,
        before.1,
        after.1
    );
}

/// Holds. Contract §17a item 2: `commit_ack` "only after the cover and the new address are
/// with the render server". The crate's own test shows that no ack goes out while the
/// compositor does not run; this one looks inside the refresh: each transaction is held for
/// 40 ms inside `Backend::commit`, and the host's log must not show the ack by then.
#[test]
fn rv0_commit_ack_leaves_only_after_the_covered_transaction_was_committed() {
    let log: Rc<RefCell<Option<std::path::PathBuf>>> = Rc::default();
    let seen: Rc<RefCell<Vec<(u64, usize)>>> = Rc::default();
    let during = {
        let (log, seen) = (log.clone(), seen.clone());
        Box::new(move |txn: u64, _: &Scene| {
            let Some(path) = log.borrow().clone() else { return };
            let acks = || std::fs::read_to_string(&path).unwrap_or_default().matches("\"commit_ack\"").count();
            if acks() == 0 {
                std::thread::sleep(Duration::from_millis(40));
            }
            seen.borrow_mut().push((txn, acks()));
        })
    };
    let (mut f, commits) = remote_fx(Ok(()), &[], Some(during));
    *log.borrow_mut() = Some(f.log.clone());
    let tab = f.shell.open_tab(slot(), "https://a.test/", NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    f.until_for(10, |f| f.commands().iter().any(|c| c["cmd"] == "commit_ack").then_some(()));
    f.run_for(Duration::from_millis(100));
    let commits = commits.borrow();
    let first_covered = commits
        .iter()
        .find(|(_, cover, address, ..)| *cover && address == "https://a.test/")
        .map(|(txn, ..)| *txn)
        .expect("a covered transaction with the committed address");
    let early: Vec<_> =
        seen.borrow().iter().filter(|(txn, acks)| *txn <= first_covered && *acks > 0).copied().collect();
    eprintln!(
        "rv0: first transaction with the cover and the committed address: {first_covered}; \
         acks in the host log while a transaction up to it was still being committed: {early:?}"
    );
    assert!(early.is_empty(), "commit_ack reached the host while the covered transaction was still being committed");
}

/// Holds. `NO_DOCUMENT` (native-surface): whatever a host sends for a target that has no
/// committed document, nothing is presented, the cover stays, and no input is admitted.
#[test]
fn rv0_a_target_without_a_document_presents_nothing_whatever_the_host_sends() {
    use native_surface::state::{Action, HandleFacts, HandleKey, Limits, Receiver, NO_DOCUMENT};
    use native_surface::wire::*;
    const TOKEN: [u8; 32] = [9; 32];
    const HOST: u32 = 77;
    const T: u64 = 5;
    const SIDE: u32 = 16;
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let (mut cases, mut frames, mut held, mut fatal) = (0, 0, 0, 0);
    for _ in 0..3000 {
        cases += 1;
        let mut rx = Receiver::new(Limits::default(), TOKEN, HOST, CAPS_MASK).spawned_at(1);
        rx.bind_target(T, 3, NO_DOCUMENT, 0).unwrap();
        let (mut seq, mut now) = (0u64, 1_000_000u64);
        let mut send = |rx: &mut Receiver, msg: Msg, facts: Option<HandleFacts>, now: u64| {
            let envelope = decode(encode(seq + 1, &msg).unwrap().as_bytes()).unwrap();
            let mut out = Vec::new();
            let result = rx.on_message(&envelope, HOST, facts, now, &mut out);
            if result.is_ok() {
                seq += 1;
            }
            (result.is_ok(), out)
        };
        let connect =
            Connect { token: TOKEN, host_pid: HOST, version_major: VERSION_MAJOR, version_minor: 0, capabilities: 0 };
        assert!(send(&mut rx, Msg::Connect(connect), None, now).0);
        let config = TargetConfig {
            target: T,
            config_seq: 1,
            logical_width: SIDE,
            logical_height: SIDE,
            scale_120: 120,
            color: ColorSpace::Srgb,
            flags: CONFIG_VISIBLE | CONFIG_FOCUSED,
            frame_rate: 60,
        };
        rx.note_config(&config).unwrap();
        for id in 1..=4u32 {
            let mut planes = [Plane::default(); MAX_PLANES];
            planes[0] = Plane { offset: 0, stride: SIDE * 4 };
            let add = BufferAdd {
                target: T,
                total_bytes: (SIDE * 4 * SIDE) as u64,
                modifier: MODIFIER_LINEAR,
                buffer_id: id,
                width: SIDE,
                height: SIDE,
                fourcc: FOURCC_ARGB8888,
                role: Role::Content,
                storage: Storage::Shm,
                plane_count: 1,
                color: ColorSpace::Srgb,
                alpha: AlphaMode::Premultiplied,
                planes,
            };
            let facts = HandleFacts::new(HandleKey(3, id as u64), add.total_bytes);
            assert!(send(&mut rx, Msg::BufferAdd(add), Some(facts), now).0);
        }
        let mut frame_id = 0u64;
        for _ in 0..24 {
            now += 20_000_000;
            let mut all = Vec::new();
            match next(6) {
                0..=2 => {
                    let generation = [(0, 0), (1, 1), (2, 2), (9, 9), (0, 3), (3, 0)][next(6) as usize];
                    frame_id += 1 + next(2);
                    let frame = Frame {
                        target: T,
                        frame_id,
                        document_generation: generation.0,
                        navigation_generation: generation.1,
                        begin_frame_seq: 0,
                        input_seq: 0,
                        paint_time_ns: 0,
                        send_time_ns: 0,
                        identity: 3,
                        buffer_id: 1 + next(4) as u32,
                        config_seq: 1,
                        role: Role::Content,
                        flags: 0,
                        content_width: SIDE,
                        content_height: SIDE,
                        logical_width: SIDE,
                        logical_height: SIDE,
                        scale_120: 120,
                        popup_x: 0,
                        popup_y: 0,
                        damage: vec![],
                    };
                    frames += 1;
                    let (ok, out) = send(&mut rx, Msg::Frame(frame), None, now);
                    if !ok {
                        fatal += 1;
                    } else if out.is_empty() {
                        held += 1;
                    }
                    all.extend(out);
                }
                3 => {
                    let _ = rx.first_paint(T, [(0, 0), (1, 1)][next(2) as usize], &mut all);
                }
                4 => {
                    let _ = rx.tick(now, &mut all);
                    rx.displayed(T, Role::Content, frame_id, &mut all);
                }
                _ => {
                    let admitted = rx.note_input(T, 1 + now, now);
                    assert!(!matches!(admitted, Ok(Some(_))), "input admitted before any document");
                }
            }
            for action in &all {
                assert!(
                    !matches!(action, Action::Present { .. } | Action::Uncover { .. }),
                    "a target without a document: {action:?}"
                );
            }
            if rx.failure().is_none() {
                assert_eq!(rx.covered(T), Some(true));
            }
        }
    }
    eprintln!("rv0: {cases} cases, {frames} frames before any commit ({held} held, {fatal} ended the channel): nothing presented, nothing uncovered, no input admitted");
}
