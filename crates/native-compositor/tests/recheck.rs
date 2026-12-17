//! The re-check probes of the compositor security review (docs/native/reviews/
//! m1-compositor-security.md, "Re-check"), kept as regression tests: buffers the receiver
//! drops leave the shell on every path, including a teardown after a protocol failure and a
//! frame retired before it reached a scene. Linux: the checks count the shell's mappings of
//! the fake host's shm buffers.

mod support;

#[cfg(target_os = "linux")]
mod linux {
    use std::time::{Duration, Instant};

    use native_engine::Command;
    use native_shell::{NavCause, ShellEvent};
    use serde_json::json;

    use super::support::*;

    /// The checks count mappings by name in this process: one test at a time.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// (mappings of the fake host's frame buffers in this process, open descriptors).
    fn held() -> (usize, usize) {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let mapped = maps.lines().filter(|l| l.contains("axio-fake-frame")).count();
        (mapped, std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0))
    }

    /// Holds. A host that exits: the shell hears of the exit first and closes the host's
    /// targets, and that path drops the buffers through `Shared::push`.
    #[test]
    fn rc0_the_buffers_of_a_host_that_exited_leave_the_shell() {
        let _serial = serial();
        let mut f = fx();
        let tab = f.open("https://a.test/", true);
        f.shown(tab);
        f.run_for(Duration::from_millis(300));
        let mut counts = vec![held()];
        let rounds = 6;
        for round in 1..=rounds {
            let old = f.target(tab);
            f.shell.test_command(tab, Command::Test(json!({"abort": true})));
            f.until_for(5, |f| {
                (f.seen.iter().filter(|e| matches!(e, ShellEvent::HostFailed { .. })).count() >= round).then_some(())
            });
            let end = Instant::now() + Duration::from_secs(10);
            while f.tab(tab).binding.is_none_or(|b| b.target == old) {
                assert!(Instant::now() < end, "never rebound: {:?}", f.seen);
                if f.tab(tab).binding.is_none() {
                    let _ = f.shell.reload(tab, NavCause::User);
                }
                f.run_for(Duration::from_millis(20));
            }
            f.shown(tab);
            f.run_for(Duration::from_millis(300));
            counts.push(held());
        }
        eprintln!(
            "rc0 (the host exits, the tab reloads, {rounds} times): (mapped frame buffers, open descriptors) with one live host each time: {counts:?}"
        );
        let (first, last) = (counts[0], counts[rounds]);
        assert!(
            last.0 <= first.0 && last.1 <= first.1 + 2,
            "buffers of failed hosts are still mapped in the shell: {counts:?}"
        );
    }

    /// Holds. A tab that was on screen when it closed: its last frame retires through
    /// `Compositor::retire`, which uses `push`.
    #[test]
    fn rc0_the_buffers_of_a_closed_shown_tab_leave_the_shell() {
        let _serial = serial();
        let mut f = fx();
        let a = f.open("https://a.test/", true);
        f.shown(a);
        f.run_for(Duration::from_millis(300));
        let mut counts = vec![held()];
        let rounds = 6;
        for i in 0..rounds {
            let b = f.open(&format!("https://c{i}.test/"), true);
            f.shown(b);
            f.shell.close_tab(b);
            f.c.select(&mut f.shell, a);
            f.shown(a);
            f.run_for(Duration::from_millis(300));
            counts.push(held());
        }
        eprintln!(
            "rc0 (a shown tab opens and closes, {rounds} times): (mapped frame buffers, open descriptors): {counts:?}"
        );
        let (first, last) = (counts[0], counts[rounds]);
        assert!(
            last.0 <= first.0 && last.1 <= first.1 + 2,
            "buffers of closed tabs are still mapped in the shell: {counts:?}"
        );
    }

    /// New problem 1. Since the fix of finding 2 a buffer the receiver drops leaves the
    /// compositor's map only in `Shared::push`; `Compositor::apply` ignores `DropBuffer`.
    /// Here the host stays alive and breaks the surface protocol, so the compositor is the
    /// first to know: its receiver tears down, and the teardown's actions go to `apply`
    /// directly. Every buffer of the host that was not on screen stays mapped in the shell,
    /// after the receiver took it off its budget, and `drop_ended_channels` waits for an
    /// empty map, so the channel stays too. Six buffers a host, one on screen.
    ///
    /// The producer is this test binary, run as the host by the fake host's `--bridge`.
    #[test]
    fn rc1_the_buffers_of_a_host_that_broke_the_protocol_leave_the_shell() {
        let _serial = serial();
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("axio-rc1-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wrapper = dir.join("producer.sh");
        let exe = std::env::current_exe().unwrap();
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexec \"{}\" rc1_producer_process --ignored --nocapture --test-threads=1\n",
                exe.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let held = || {
            let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
            let mapped = maps.lines().filter(|l| l.contains("axio-rc1")).count();
            (mapped, std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0))
        };

        let mut f = fx_bridge(&wrapper, &[("RC_PRODUCER", "1")]);
        let tab = f.shell.open_tab(slot(), "https://gen1.test/", NavCause::User, true).unwrap();
        f.c.select(&mut f.shell, tab);
        let mut counts = Vec::new();
        let rounds = 6;
        for round in 1..=rounds {
            f.until_for(10, |f| (f.tab(tab).nav.host_generation() == 1 && !f.tab(tab).cover.covered()).then_some(()));
            f.run_for(Duration::from_millis(150));
            counts.push(held());
            let old = f.target(tab);
            f.until_for(10, |f| (f.c.stats().channel_failures.len() >= round).then_some(()));
            if round == rounds {
                break;
            }
            let end = Instant::now() + Duration::from_secs(15);
            while f.tab(tab).binding.is_none_or(|b| b.target == old) {
                assert!(Instant::now() < end, "never rebound: {:?}", f.seen);
                if f.tab(tab).binding.is_none() {
                    let _ = f.shell.reload(tab, NavCause::User);
                }
                f.run_for(Duration::from_millis(20));
            }
        }
        f.run_for(Duration::from_millis(1500));
        let end = held();
        let failures = f.c.stats().channel_failures.clone();
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!(
            "rc1 ({rounds} hosts in a row, each registers 6 buffers and then breaks the protocol): \
             (mapped frame buffers, open descriptors) while each host was live: {counts:?}; after the last one failed: {end:?}; \
             channel failures {failures:?}"
        );
        assert!(failures.iter().all(|(_, reason)| reason == "unknown_buffer"), "{failures:?}");
        assert!(
            counts[rounds - 1].0 <= counts[0].0 && end.0 <= 1,
            "buffers of hosts that failed are still mapped in the shell: live {counts:?}, at the end {end:?}"
        );
    }

    /// New problem 1, with an honest host. A background tab paints once and is closed. Its
    /// last frame never reached a scene, so it retires inside `apply`, and the `DropBuffer`
    /// that follows is ignored there: the buffer stays mapped and the channel stays.
    #[test]
    fn rc1_the_last_buffer_of_a_closed_background_tab_leaves_the_shell() {
        let _serial = serial();
        let dir = std::env::temp_dir().join(format!("axio-rc1b-{}", std::process::id()));
        let wrapper = producer_script(&dir);
        let mut f = fx_bridge(&wrapper, &[("RC_PRODUCER", "1"), ("RC_MODE", "honest")]);
        // Never selected: every frame of it is a hidden tab's.
        let tab = f.shell.open_tab(slot(), "https://gen1.test/", NavCause::User, false).unwrap();
        f.until_for(10, |f| (f.tab(tab).nav.host_generation() == 1 && f.c.stats().hidden_presents > 0).then_some(()));
        f.run_for(Duration::from_millis(200));
        let open = held_named("axio-rc1");
        f.shell.close_tab(tab);
        f.run_for(Duration::from_millis(1500));
        let closed = held_named("axio-rc1");
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!(
            "rc1 (a background tab paints once and closes; honest host, 6 buffers): mapped frame buffers while open {}, \
             1.5 s after the close {}; hidden presents {}, channel failures {:?}",
            open.0,
            closed.0,
            f.c.stats().hidden_presents,
            f.c.stats().channel_failures
        );
        assert_eq!(closed.0, 0, "a buffer of the closed tab is still mapped in the shell");
    }

    fn held_named(name: &str) -> (usize, usize) {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        let mapped = maps.lines().filter(|l| l.contains(name)).count();
        (mapped, std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0))
    }

    /// A script that runs this test binary as the host (the fake host's `--bridge` starts it).
    fn producer_script(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let wrapper = dir.join("producer.sh");
        let exe = std::env::current_exe().unwrap();
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexec \"{}\" rc1_producer_process --ignored --nocapture --test-threads=1\n",
                exe.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        wrapper
    }

    #[test]
    #[ignore = "the producer process of rc1 (started by the bridge script)"]
    fn rc1_producer_process() {
        if std::env::var("RC_PRODUCER").as_deref() == Ok("1") {
            super::producer::run();
        }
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
            let fd = fd::memfd("axio-rc1", size, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW).expect("memfd");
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
        // Six buffers, one frame; then, alive and well otherwise, one message the
        // protocol forbids (removing a buffer that was never registered).
        let buffers: Vec<Pixels> = (1..=6).map(|id| host.add(id)).collect();
        say(serde_json::json!({"event": "commit", "target": target, "gen": 1}));
        host.pump(Duration::from_millis(60));
        host.paint(1, &buffers[0], A);
        say(serde_json::json!({"event": "first_paint", "target": target, "gen": 1}));
        host.pump(Duration::from_millis(900));
        if std::env::var("RC_MODE").as_deref() != Ok("honest") {
            host.send(&Msg::BufferRemove(BufferRemove { target, buffer_id: 99 }), &[]);
            say(serde_json::json!({"event": "rv", "step": "violated"}));
        }
        let end = Instant::now() + Duration::from_secs(20);
        while !host.closed && Instant::now() < end {
            host.pump(Duration::from_millis(50));
        }
    }
}
