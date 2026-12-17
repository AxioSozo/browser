//! The real Chromium host (CEF, test build), headless, under the shell's supervisor, which
//! starts it from a pin and speaks `axio-control/1` to it, as with every engine. macOS:
//! windowless rendering into IOSurfaces over the Mach surface channel, pinned as its app
//! bundle. Linux: CEF's software frames into udmabuf or sealed-memfd buffers over the
//! SOCK_SEQPACKET channel, pinned as its output directory, started as the product shell
//! starts hosts (a cgroup and `axio-host-launch`'s namespaces, or no host; Chromium's own
//! sandbox inside them). Pages come only from a local fixture (every host name maps to
//! 127.0.0.1 in the test build; nothing leaves the machine).
//!
//!   AXIO_CEF_HOST=<out>/AxioChromiumHost.app/Contents/MacOS/AxioChromiumHost   (macOS)
//!   AXIO_CEF_HOST=<out>/AxioChromiumHost2                                      (Linux)
//!       cargo test -p native-compositor --test cef -- --ignored --test-threads 1

mod support;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use native_shell::{NavCause, ShellEvent};
use support::*;

/// `/color/<rrggbb>`: a page of one colour. Anything else: 404.
fn fixture() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                if reader.read_line(&mut request).is_err() {
                    return;
                }
                let mut header = String::new();
                while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                    header.clear();
                }
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let mut stream = stream;
                // `?anim`: a box moves every animation frame, so frames stream until the
                // navigation commits.
                let (path, anim) = match path.split_once('?') {
                    Some((p, q)) => (p, q.contains("anim")),
                    None => (path, false),
                };
                let script = if anim {
                    "<div id=b style='position:absolute;left:0;top:0;width:8px;height:8px;background:#000'></div>\
                     <script>let i=0;(function t(){i++;b.style.left=(i%40)+'px';requestAnimationFrame(t)})()</script>"
                } else {
                    ""
                };
                let response = match path.strip_prefix("/color/") {
                    Some(hex) if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) => {
                        let body = format!(
                            "<!doctype html><meta charset=utf-8><title>{hex}</title><style>html,body{{margin:0;height:100%;background:#{hex}}}</style>{script}"
                        );
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                };
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    port
}

fn rgb(bgra: u32) -> (u8, u8, u8) {
    ((bgra >> 16) as u8, (bgra >> 8) as u8, bgra as u8)
}
fn is(px: u32, want: (u8, u8, u8)) -> bool {
    let (r, g, b) = rgb(px);
    let near = |a: u8, b: u8| (a as i32 - b as i32).abs() < 48;
    near(r, want.0) && near(g, want.1) && near(b, want.2)
}

#[test]
#[ignore = "needs AXIO_CEF_HOST (the Chromium host's test build)"]
fn the_chromium_host_never_shows_an_old_pixel_under_a_new_address() {
    let host = PathBuf::from(std::env::var("AXIO_CEF_HOST").expect("AXIO_CEF_HOST"));
    let port = fixture();
    let mut f = fx_chromium(&host);
    let pages = [("red", (255, 0, 0), "ff0000"), ("green", (0, 255, 0), "00ff00"), ("blue", (0, 0, 255), "0000ff")];
    let url = |name: &str, hex: &str| format!("http://{name}.test:{port}/color/{hex}");
    let tab = f.shell.open_tab(chromium_slot(), &url(pages[0].0, pages[0].2), NavCause::User, true).unwrap();
    f.c.select(&mut f.shell, tab);
    for (i, (name, color, hex)) in pages.iter().enumerate() {
        if i > 0 {
            f.shell.navigate(tab, &url(name, hex), NavCause::User).unwrap();
        }
        let want = url(name, hex);
        f.until_for(30, |f| {
            let last = f.frames.last()?;
            (last.url == want && !last.report.covered && is(last.center, *color)).then_some(())
        });
        f.run_for(Duration::from_millis(200));
    }
    // Frames stream from an animated page up to the navigation; then two navigations back
    // to back.
    let animated = format!("http://anim.test:{port}/color/ff0000?anim=1");
    f.shell.navigate(tab, &animated, NavCause::User).unwrap();
    f.until_for(30, |f| {
        let last = f.frames.last()?;
        (last.url == animated && !last.report.covered && is(last.center, (255, 0, 0))).then_some(())
    });
    f.run_for(Duration::from_millis(300));
    let streamed = f.c.stats().presents;
    let left = f.frames.len();
    f.shell.navigate(tab, &url("green", "00ff00"), NavCause::User).unwrap();
    f.run_for(Duration::from_millis(30));
    f.shell.navigate(tab, &url("blue", "0000ff"), NavCause::User).unwrap();
    let last_url = url("blue", "0000ff");
    f.until_for(30, |f| {
        let last = f.frames.last()?;
        (last.url == last_url && !last.report.covered && is(last.center, (0, 0, 255))).then_some(())
    });
    f.run_for(Duration::from_millis(200));
    let after: Vec<_> = f.frames[left..].iter().filter(|s| s.url != animated).collect();
    assert!(!after.is_empty());
    for s in after {
        assert!(s.report.covered || !is(s.center, (255, 0, 0)), "the animated page's red under {}: {s:?}", s.url);
    }
    eprintln!("animated page presents: {}", streamed);

    // Under each address only that page's colour (or the cover) ever showed.
    for s in &f.frames {
        for (name, color, hex) in &pages {
            if s.url == url(name, hex) && !s.report.covered {
                assert!(is(s.center, *color), "{} showed {:08x}: {s:?}", s.url, s.center);
            }
            if s.url != url(name, hex) && s.url != animated && !s.report.covered && s.url.contains(".test:") {
                assert!(!is(s.center, *color) || s.url.contains(name), "{} showed another page's colour: {s:?}", s.url);
            }
        }
    }
    let stats = f.c.stats();
    eprintln!(
        "cef ({}): refreshes {}, presents {}, releases {}, timing {}",
        f.c.backend_name(),
        f.frames.len(),
        stats.presents,
        stats.releases,
        f.c.timing().summary().json()
    );
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
    assert!(stats.channel_failures.is_empty(), "{:?}", stats.channel_failures);
}

/// M1 T3 through the product path: the shell's first tab starts the host (pin check, spawn,
/// hello, CONNECT) and the first page is shown uncovered; then the tab closes and the shell's
/// idle stop (`Shell::stop_idle_hosts`: `quit`, a kill after the grace) leaves zero
/// processes (`HostEnded { left: None }`). Five rounds.
#[test]
#[ignore = "needs AXIO_CEF_HOST (the Chromium host's test build)"]
fn the_chromium_host_starts_shows_a_page_and_stops_to_zero_processes() {
    let host = PathBuf::from(std::env::var("AXIO_CEF_HOST").expect("AXIO_CEF_HOST"));
    let port = fixture();
    let mut f = fx_chromium(&host);
    let mut t3 = Vec::new();
    let mut stops = Vec::new();
    for round in 0..5 {
        let want = format!("http://round{round}.test:{port}/color/ff0000");
        let began = Instant::now();
        let tab = f.shell.open_tab(chromium_slot(), &want, NavCause::User, true).unwrap();
        f.c.select(&mut f.shell, tab);
        f.until_for(30, |f| {
            let last = f.frames.last()?;
            (last.url == want && !last.report.covered && is(last.center, (255, 0, 0))).then_some(())
        });
        t3.push(began.elapsed().as_secs_f64() * 1e3);
        f.shell.close_tab(tab);
        let ended = f.seen.len();
        let stopping = Instant::now();
        assert_eq!(f.shell.stop_idle_hosts(), 1);
        let left = f.until_for(15, |f| {
            f.seen[ended..].iter().find_map(|e| match e {
                ShellEvent::HostEnded { left, .. } => Some(left.clone()),
                _ => None,
            })
        });
        stops.push(stopping.elapsed().as_secs_f64() * 1e3);
        assert_eq!(left, None, "round {round}: the stopped host left processes behind");
        assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::HostFailed { .. })), "{:?}", f.seen);
    }
    let median = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    };
    let tree = f.seen.iter().find_map(|e| match e {
        ShellEvent::HostReady { tree, .. } => Some(tree.clone()),
        _ => None,
    });
    eprintln!("chromium tree boundary: {tree:?}");
    eprintln!(
        "chromium T3 (open_tab -> first page uncovered) ms {:?} median {:.0}; stop -> zero processes ms {:?} median {:.0}",
        t3.clone(),
        median(&mut t3.clone()),
        stops.clone(),
        median(&mut stops.clone())
    );
    assert!(f.c.errors().is_empty(), "{:?}", f.c.errors());
}

/// M1 T3 as the product has it (M2.4 review, finding 4): nobody calls `stop_idle_hosts`.
/// The last tab closes; the shell's own idle rule (`ShellConfig::idle_stop`, 10 s) stops the
/// host and zero processes are left; the next tab starts a new host and shows its page.
/// Three rounds: close -> zero processes, and the re-spawn's T3.
#[test]
#[ignore = "needs AXIO_CEF_HOST (the Chromium host's test build)"]
fn an_idle_chromium_host_ends_by_the_shells_own_rule_and_a_new_tab_starts_another() {
    let host = PathBuf::from(std::env::var("AXIO_CEF_HOST").expect("AXIO_CEF_HOST"));
    let port = fixture();
    let mut f = fx_chromium(&host);
    let idle = native_shell::ShellConfig::default().idle_stop.expect("an idle rule");
    let (mut zero, mut t3) = (Vec::new(), Vec::new());
    for round in 0..4 {
        let want = format!("http://idle{round}.test:{port}/color/ff0000");
        let began = Instant::now();
        let tab = f.shell.open_tab(chromium_slot(), &want, NavCause::User, true).unwrap();
        f.c.select(&mut f.shell, tab);
        f.until_for(30, |f| {
            let last = f.frames.last()?;
            (last.url == want && !last.report.covered && is(last.center, (255, 0, 0))).then_some(())
        });
        if round > 0 {
            t3.push(began.elapsed().as_secs_f64() * 1e3);
        }
        if round == 3 {
            break;
        }
        f.shell.close_tab(tab);
        let from = f.seen.len();
        let closed = Instant::now();
        let left = f.until_for(idle.as_secs() + 15, |f| {
            f.seen[from..].iter().find_map(|e| match e {
                ShellEvent::HostEnded { left, .. } => Some(left.clone()),
                _ => None,
            })
        });
        let took = closed.elapsed();
        assert_eq!(left, None, "round {round}: the idle host left processes behind");
        assert!(took >= idle && took < idle + Duration::from_secs(3), "round {round}: ended after {took:?}");
        zero.push(took.as_secs_f64() * 1e3);
    }
    assert!(!f.seen.iter().any(|e| matches!(e, ShellEvent::HostFailed { .. })), "{:?}", f.seen);
    eprintln!(
        "chromium idle: close -> zero processes ms {zero:?} (idle rule {} ms); re-spawn T3 (open_tab -> first page uncovered) ms {t3:?}",
        idle.as_millis()
    );
}
