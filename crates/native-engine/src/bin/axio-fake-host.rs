//! TEST ONLY: an engine host that speaks the control protocol (`axio-control/1`) and
//! misbehaves on command. No engine, no window, no pixels: it writes lines to the channel
//! the shell placed at fd 3.
//!
//! Its hello says `test_hooks: true`, so a supervisor that does not allow test hosts refuses
//! it (`test_host_in_product`).
//!
//! Arguments (they come from the pin, like a real host's):
//!   --scenario <name>      how the start goes (see `hello`): good, no_hello, wrong_token,
//!                          wrong_pid, protocol_2, hello_bad_type, says_sandboxed,
//!                          fatal_at_start, exit_at_start, wrong_engine, wrong_build,
//!                          wrong_presentation, no_heartbeat, never_reads, report
//!   --engine <name> --build-id <id> --presentation frames|remote_layer --restore-full
//!   --heartbeat-ms <n>
//!   --layer auto|manual    remote_layer: publish a `layer` per target at `create` (auto,
//!                          the default), or leave it to the test's `raw` lines (manual)
//!   --bridge               a real host's surface producer paints (see `bridge_start`)
//! Every command it reads and every misbehaviour is logged as one JSON line on stderr.
//!
//! Commands from the shell: init, create, navigate, reload, close, commit_ack, cover,
//! visibility, answer, quit, and `test` with one of:
//!   {"raw": "<line>"}               write this line as it is (may be malformed)
//!   {"raw_no_newline": "<text>"}    write this text without a newline
//!   {"repeat": n, "line": "<line>"} write the line n times, in a thread of its own (a flood)
//!   {"exit": code} | {"abort": true} | {"hang": true} | {"stop_heartbeat": true}
//!   {"stop_reading": true} | {"spawn_child": true} | {"sleep_ms": n}
//!   {"spawn_escapee": true}         a child in a session of its own (`setsid`)
//!   {"spawn_orphan": true}          a process in a session of its own whose parent exits at
//!                                   once (a double fork): it goes to init or a subreaper
//!   {"spawn_host_killer": ms}       such an orphan that SIGKILLs this host after ms, then stays
//!   {"spawn_hopper": "<marker>"}    such an orphan that starts its successor and exits every
//!                                   50 ms (a new pid each time), with AXIO_HOPPER=<marker>
//!   {"spawn_sleeper": n}            a child with n idle threads (another copy of this binary,
//!                                   `--sleeper n`), for the cost of walking a big tree
//!   {"fds": true}                   log the open descriptors and the environment
//!   {"surface": {...}}              frames on the surface channel (`fake_surface`):
//!       "frames": bool              paint a frame of each committed document (default true)
//!       "early": bool               paint the new document before its commit is sent
//!       "stale": n                  after a commit, paint n frames of the document before
//!       "delay_ms": n               paint the new document n ms after its first_paint
//!       "paint_hidden": bool        paint while the target's config says hidden
//!       "paint": {"target", "gen", "count"}   paint now
//!
//! With `init.surface` (the supervisor's `surface_channels`) the host connects an
//! engine-surface-v2 channel and paints frames whose colour names target and generation.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

#[path = "fake_host/surface.rs"]
mod fake_surface;

struct Out {
    stream: Mutex<UnixStream>,
}

impl Out {
    fn raw(&self, bytes: &[u8]) {
        let mut stream = self.stream.lock().expect("out");
        if stream.write_all(bytes).is_err() {
            std::process::exit(0);
        }
    }
    fn event(&self, value: Value) {
        let mut line = serde_json::to_vec(&value).expect("json");
        line.push(b'\n');
        self.raw(&line);
    }
}

fn note(value: Value) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{value}");
}

fn descriptors() -> Vec<u64> {
    let dir = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    let mut fds: Vec<u64> = std::fs::read_dir(dir)
        .map(|entries| entries.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok()).collect())
        .unwrap_or_default();
    fds.sort_unstable();
    fds
}

/// Runs `script` under `sh` in the background, detached (`setsid`, its own session) and
/// orphaned (the `sh` that started it exits at once). Returns the orphan's pid.
fn orphan(script: &str, env: &[(&str, String)]) -> u32 {
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args(["-c", &format!("setsid /bin/sh -c '{script}' </dev/null >/dev/null 2>&1 & echo $!")])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    command
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--sleeper") {
        let threads: usize = std::env::args().nth(2).and_then(|n| n.parse().ok()).unwrap_or(1);
        for _ in 0..threads {
            std::thread::spawn(|| std::thread::sleep(Duration::from_secs(3600)));
        }
        std::thread::sleep(Duration::from_secs(3600));
        return;
    }
    let mut args = std::env::args().skip(1);
    let mut scenario = "good".to_owned();
    let mut engine = "fake".to_owned();
    let mut build_id = "fake-1".to_owned();
    let mut presentation = "frames".to_owned();
    let mut restore_full = false;
    let mut heartbeat_ms = 1000u64;
    let mut bridge = false;
    // Remote-layer mode: publish one `layer` per target at `create` (`manual`: the test
    // sends it itself, through `raw`).
    let mut layer_auto = true;
    // `--lifecycle`: report `lifecycle` (contract §21.9) and obey `freeze`; awake reasons
    // come from the test (`test {awake: [...]}`).
    let mut lifecycle = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scenario" => scenario = args.next().unwrap_or_default(),
            "--engine" => engine = args.next().unwrap_or_default(),
            "--build-id" => build_id = args.next().unwrap_or_default(),
            "--presentation" => presentation = args.next().unwrap_or_default(),
            "--restore-full" => restore_full = true,
            "--layer" => layer_auto = args.next().as_deref() != Some("manual"),
            "--bridge" => bridge = true,
            "--lifecycle" => lifecycle = true,
            "--heartbeat-ms" => heartbeat_ms = args.next().and_then(|v| v.parse().ok()).unwrap_or(1000),
            _ => {}
        }
    }
    // Before taking the channel: what did this process inherit?
    note(
        json!({"start": true, "pid": std::process::id(), "fds": descriptors(), "env": std::env::vars().map(|(k, _)| k).collect::<Vec<_>>(), "args": std::env::args().collect::<Vec<_>>()}),
    );
    let stream = match native_engine::sys::take_inherited_channel(3) {
        Ok(stream) => stream,
        Err(error) => {
            note(json!({"no_channel": error.to_string()}));
            std::process::exit(3);
        }
    };
    let out = Arc::new(Out { stream: Mutex::new(stream.try_clone().expect("clone")) });
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        std::process::exit(0);
    }
    let init: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    note(json!({"init": init.clone()}));
    let token = init["token"].as_str().unwrap_or("").to_owned();
    let identity = init["identity"].as_u64().unwrap_or(0) as u32;
    // Bridge mode: a real host's surface producer paints instead (see `bridge`).
    let remote_out = (presentation == "remote_layer").then(|| out.clone());
    let surface = if bridge { None } else { fake_surface::start(&init["surface"], identity, remote_out) };
    let bridge_nav = Arc::new(Mutex::new(0u64));
    note(json!({"surface_channel": surface.is_some()}));
    let (mut frames_on, mut early, mut stale, mut delay_ms) = (true, false, 0u32, 0u64);

    match scenario.as_str() {
        "no_hello" => std::thread::sleep(Duration::from_secs(60)),
        "fatal_at_start" => out.event(json!({"event": "fatal", "reason": "cannot start"})),
        "exit_at_start" => std::process::exit(7),
        _ => {}
    }
    let mut hello = json!({
        "event": "hello", "token": token,
        // Bridge mode: the spawned process is the producer (our parent, the script that
        // started us and then exec'd it).
        "pid": if bridge { std::os::unix::process::parent_id() } else { std::process::id() },
        "protocol": 1, "engine": engine,
        "build_id": build_id, "test_hooks": true, "restore_full": restore_full, "presentation": presentation,
    });
    match scenario.as_str() {
        "wrong_token" => hello["token"] = json!("0".repeat(32)),
        "wrong_pid" => hello["pid"] = json!(1),
        "protocol_2" => hello["protocol"] = json!(2),
        "hello_bad_type" => hello["test_hooks"] = json!(1),
        "says_sandboxed" => hello["sandboxed"] = json!(true),
        "wrong_engine" => hello["engine"] = json!("other"),
        "wrong_build" => hello["build_id"] = json!("other"),
        "wrong_presentation" => {
            hello["presentation"] = json!(if presentation == "frames" { "remote_layer" } else { "frames" })
        }
        _ => {}
    }
    out.event(hello);

    let beating = Arc::new(AtomicBool::new(scenario != "no_heartbeat"));
    {
        let (out, beating) = (out.clone(), beating.clone());
        std::thread::spawn(move || {
            let mut n = 0u64;
            loop {
                std::thread::sleep(Duration::from_millis(heartbeat_ms));
                if beating.load(Ordering::Relaxed) {
                    n += 1;
                    out.event(json!({"event": "heartbeat", "n": n}));
                }
            }
        });
    }
    if scenario == "never_reads" {
        std::thread::sleep(Duration::from_secs(120));
    }

    if bridge {
        bridge_start(&init, identity, out.clone(), bridge_nav.clone());
    }
    let mut generation: HashMap<u64, u64> = HashMap::new();
    // Lifecycle (`--lifecycle`): per target (visible, frozen, awake reasons).
    let mut life: HashMap<u64, (bool, bool, Vec<String>)> = HashMap::new();
    let report = |out: &Out, target: u64, gen: u64, l: &(bool, bool, Vec<String>), refused: Option<&str>| {
        let state = if l.1 {
            "frozen"
        } else if l.0 {
            "running"
        } else {
            "background"
        };
        let mut event = json!({"event": "lifecycle", "target": target, "gen": gen, "state": state, "awake": l.2, "freezable": true});
        if let Some(why) = refused {
            event["refused"] = json!(why);
        }
        out.event(event);
    };
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            note(json!({"eof": true}));
            std::process::exit(0);
        }
        let command: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        note(json!({"cmd": command.clone()}));
        let target = command["target"].as_u64().unwrap_or(0);
        let id = command["id"].as_u64();
        match command["cmd"].as_str().unwrap_or("") {
            "create" if bridge => {
                // The producer commits by itself; its first commit answers this create.
                *bridge_nav.lock().unwrap() = command["nav"].as_u64().unwrap_or(0);
                if let Some(id) = id {
                    out.event(json!({"event": "completed", "id": id, "ok": true}));
                }
            }
            "create" | "navigate" | "reload"
                if command["url"].as_str().is_some_and(|u| u.starts_with("https://refused.test/")) =>
            {
                // An engine that refuses to start a load (WebKit: `denied_url`): it answers
                // and nothing else happens.
                if let Some(id) = id {
                    out.event(json!({"event": "completed", "id": id, "ok": false, "error": "denied_url"}));
                }
            }
            "create" | "navigate" | "reload" => {
                let url = command["url"].as_str().map(str::to_owned).unwrap_or_else(|| "http://a.test/".to_owned());
                let nav = command["nav"].as_u64().unwrap_or(0);
                let gen = generation.entry(target).or_insert(0);
                let old = *gen;
                let new = old + 1;
                if let (Some(surface), true) = (&surface, early && frames_on) {
                    let _ = surface.tx.send(fake_surface::Request::Paint { target, gen: new, count: 1 });
                    std::thread::sleep(Duration::from_millis(30));
                }
                if let Some(id) = id {
                    out.event(json!({"event": "completed", "id": id, "ok": true}));
                }
                if command["cmd"] == "create" && presentation == "remote_layer" && layer_auto {
                    // A context id of this target, once (§17a); the fake host has no tree.
                    let context_id = 0x7000_0000u64 | (target & 0xFFFF);
                    out.event(json!({"event": "layer", "target": target, "context_id": context_id, "w": 300.0, "h": 160.0, "scale": 1.0}));
                }
                out.event(json!({"event": "nav_start", "target": target, "gen": *gen, "nav": nav, "url": url}));
                *gen += 1;
                let secure = url.starts_with("https://");
                out.event(json!({"event": "commit", "target": target, "gen": *gen, "nav": nav, "url": url, "secure_content": secure}));
                out.event(json!({"event": "title", "target": target, "gen": *gen, "title": format!("title {}", *gen)}));
                if let Some(surface) = &surface {
                    use fake_surface::Request;
                    // A slow engine: nothing to repaint until its frame is ready.
                    let current = (frames_on && delay_ms == 0).then_some(new);
                    let _ = surface.tx.send(Request::Current { target, gen: current });
                    if stale > 0 && old > 0 {
                        let _ = surface.tx.send(Request::Paint { target, gen: old, count: stale });
                    }
                }
                out.event(json!({"event": "first_paint", "target": target, "gen": *gen}));
                if let (Some(surface), true, false) = (&surface, frames_on, early) {
                    if delay_ms > 0 {
                        let tx = surface.tx.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(delay_ms));
                            let _ = tx.send(fake_surface::Request::Current { target, gen: Some(new) });
                            let _ = tx.send(fake_surface::Request::Paint { target, gen: new, count: 1 });
                        });
                    } else {
                        let _ = surface.tx.send(fake_surface::Request::Paint { target, gen: new, count: 1 });
                    }
                }
                out.event(json!({"event": "load", "target": target, "gen": *gen}));
                if lifecycle {
                    let visible = command["visible"].as_bool();
                    let l = life.entry(target).or_insert((false, false, vec![]));
                    if let Some(visible) = visible {
                        l.0 = visible;
                    }
                    // A load runs the target (an agent's or the user's command).
                    l.1 = false;
                    report(&out, target, *gen, l, None);
                }
            }
            "visibility" | "freeze" if lifecycle => {
                let gen = generation.get(&target).copied().unwrap_or(0);
                let l = life.entry(target).or_insert((false, false, vec![]));
                let mut refused = None;
                if command["cmd"] == "visibility" {
                    l.0 = command["visible"].as_bool().unwrap_or(false);
                    if l.0 {
                        l.1 = false;
                    }
                } else if command["frozen"] == true {
                    if l.0 {
                        refused = Some("not_hidden");
                    } else if !l.2.is_empty() {
                        refused = Some("awake");
                    } else {
                        l.1 = true;
                    }
                } else {
                    l.1 = false;
                }
                if gen > 0 {
                    report(&out, target, gen, l, refused);
                }
            }
            "close" => {
                generation.remove(&target);
                life.remove(&target);
                if let Some(surface) = &surface {
                    let _ = surface.tx.send(fake_surface::Request::Forget { target });
                }
            }
            "quit" => std::process::exit(0),
            "test" => {
                let action = &command["do"];
                if let Some(remote) = action.get("remote") {
                    // Remote layer (contract §17a.1): {"layer_delay_ms": n | null} and
                    // {"text_input": {"target", "gen", "mode": "password" | "text" | "none"}}.
                    if let Some(surface) = &surface {
                        if let Some(delay) = remote.get("layer_delay_ms") {
                            let _ = surface.tx.send(fake_surface::Request::LayerDelay(delay.as_u64()));
                        }
                        let text = &remote["text_input"];
                        if let (Some(t), Some(g)) = (text["target"].as_u64(), text["gen"].as_u64()) {
                            use native_surface::wire::TextMode;
                            let mode = match text["mode"].as_str() {
                                Some("password") => TextMode::Password,
                                Some("text") => TextMode::Text,
                                _ => TextMode::None,
                            };
                            let _ = surface.tx.send(fake_surface::Request::TextInput { target: t, gen: g, mode });
                        }
                    }
                    note(json!({"remote_mode": remote.clone()}));
                } else if let Some(mode) = action.get("surface") {
                    frames_on = mode["frames"].as_bool().unwrap_or(frames_on);
                    early = mode["early"].as_bool().unwrap_or(early);
                    stale = mode["stale"].as_u64().map_or(stale, |n| n as u32);
                    delay_ms = mode["delay_ms"].as_u64().unwrap_or(delay_ms);
                    if let Some(surface) = &surface {
                        if let Some(on) = mode["paint_hidden"].as_bool() {
                            let _ = surface.tx.send(fake_surface::Request::PaintHidden(on));
                        }
                        let paint = &mode["paint"];
                        if let (Some(t), Some(g)) = (paint["target"].as_u64(), paint["gen"].as_u64()) {
                            let count = paint["count"].as_u64().unwrap_or(1) as u32;
                            let _ = surface.tx.send(fake_surface::Request::Paint { target: t, gen: g, count });
                        }
                    }
                    note(
                        json!({"surface_mode": {"frames": frames_on, "early": early, "stale": stale, "delay_ms": delay_ms}}),
                    );
                } else if let (true, Some(reasons)) = (lifecycle, action["awake"].as_array()) {
                    let t = action["target"].as_u64().unwrap_or(target);
                    let gen = generation.get(&t).copied().unwrap_or(0);
                    let l = life.entry(t).or_insert((false, false, vec![]));
                    l.2 = reasons.iter().filter_map(|r| r.as_str().map(str::to_owned)).collect();
                    // A reason cannot start in a frozen page; told one anyway, the fake host
                    // runs the target (a frozen state never has reasons, §21.9).
                    if !l.2.is_empty() {
                        l.1 = false;
                    }
                    report(&out, t, gen, l, None);
                } else if let Some(raw) = action["raw"].as_str() {
                    out.raw(format!("{raw}\n").as_bytes());
                } else if let Some(raw) = action["raw_no_newline"].as_str() {
                    out.raw(raw.as_bytes());
                } else if let Some(count) = action["repeat"].as_u64() {
                    let text = format!("{}\n", action["line"].as_str().unwrap_or(""));
                    let out = out.clone();
                    std::thread::spawn(move || {
                        let began = std::time::Instant::now();
                        for _ in 0..count {
                            out.raw(text.as_bytes());
                        }
                        note(json!({"flood_written_ms": began.elapsed().as_millis() as u64, "lines": count}));
                    });
                } else if let Some(code) = action["exit"].as_i64() {
                    std::process::exit(code as i32);
                } else if action["abort"].as_bool() == Some(true) {
                    std::process::abort();
                } else if action["hang"].as_bool() == Some(true) {
                    beating.store(false, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_secs(3600));
                } else if action["stop_heartbeat"].as_bool() == Some(true) {
                    beating.store(false, Ordering::Relaxed);
                } else if action["stop_reading"].as_bool() == Some(true) {
                    std::thread::sleep(Duration::from_secs(3600));
                } else if action["spawn_child"].as_bool() == Some(true) {
                    let child = std::process::Command::new("/bin/sleep").arg("60").spawn();
                    note(json!({"child": child.map(|c| c.id()).unwrap_or(0)}));
                } else if action["spawn_escapee"].as_bool() == Some(true) {
                    // A helper that leaves the host's process group and session (util-linux
                    // `setsid`: not a group leader, so it calls setsid() and execs in place).
                    // macOS has no `setsid` tool: perl calls setsid() and execs.
                    let child = if cfg!(target_os = "macos") {
                        std::process::Command::new("/usr/bin/perl")
                            .args(["-e", "use POSIX; POSIX::setsid() or die; exec '/bin/sleep', '60'"])
                            .spawn()
                    } else {
                        std::process::Command::new("setsid").args(["/bin/sleep", "60"]).spawn()
                    };
                    note(json!({"escapee": child.map(|c| c.id()).unwrap_or(0)}));
                } else if action["spawn_orphan"].as_bool() == Some(true) {
                    note(json!({"orphan": orphan("exec /bin/sleep 60", &[])}));
                } else if let Some(ms) = action["spawn_host_killer"].as_u64() {
                    let host = std::process::id().to_string();
                    let script = format!("sleep {}; kill -9 $AXIO_HOST; exec /bin/sleep 60", ms as f64 / 1000.0);
                    note(json!({"killer": orphan(&script, &[("AXIO_HOST", host)])}));
                } else if let Some(marker) = action["spawn_hopper"].as_str() {
                    // Each generation sleeps, starts the next in the background and exits.
                    let step = "sleep 0.05; /bin/sh -c \"$AXIO_STEP\" & exit 0".to_owned();
                    let env = [("AXIO_HOPPER", marker.to_owned()), ("AXIO_STEP", step)];
                    note(json!({"hopper": orphan("eval \"$AXIO_STEP\"", &env)}));
                } else if let Some(threads) = action["spawn_sleeper"].as_u64() {
                    let child = std::env::current_exe().and_then(|exe| {
                        std::process::Command::new(exe).args(["--sleeper", &threads.to_string()]).spawn()
                    });
                    note(json!({"sleeper": child.map(|c| c.id()).unwrap_or(0)}));
                } else if let Some(ms) = action["sleep_ms"].as_u64() {
                    std::thread::sleep(Duration::from_millis(ms));
                } else if action["fds"].as_bool() == Some(true) {
                    note(json!({"fds_now": descriptors()}));
                }
            }
            _ => {}
        }
    }
}

/// Bridge mode (test only): a real engine host's surface producer runs as the process the
/// supervisor spawned (a script started this bridge, then exec'd the producer with the
/// surface channel as its fd 3), and this bridge speaks the control channel for it: the
/// producer's token and identity go to it on our stdout, and its `commit` / `first_paint`
/// lines from our stdin become control events (target 1, the address `https://gen<N>.test/`).
fn bridge_start(init: &Value, identity: u32, out: Arc<Out>, nav: Arc<Mutex<u64>>) {
    let token = init["surface"]["token"].as_str().unwrap_or("").to_owned();
    {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{token}\n{identity} normal");
        let _ = stdout.flush();
    }
    std::thread::spawn(move || {
        let mut first = true;
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let event: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            note(json!({"producer": event.clone()}));
            let target = event["target"].as_u64().unwrap_or(1);
            let gen = event["gen"].as_u64().unwrap_or(0);
            match event["event"].as_str().unwrap_or("") {
                "commit" => {
                    let nav = if first { *nav.lock().unwrap() } else { 0 };
                    first = false;
                    let url = format!("https://gen{gen}.test/");
                    out.event(json!({"event": "commit", "target": target, "gen": gen, "nav": nav, "url": url, "secure_content": true}));
                }
                "first_paint" => out.event(json!({"event": "first_paint", "target": target, "gen": gen})),
                _ => {}
            }
        }
        note(json!({"producer_eof": true}));
    });
}
