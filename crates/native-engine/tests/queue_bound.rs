//! Review finding 1 (`rv1`, inverted): the queue to the shell is bounded while the shell's
//! thread does not poll. A host repeats one latest-state event with an 8,000-character
//! address for 5 s and nothing polls (a window that gets no refresh). Each replaced entry
//! drops its event at once, and the reader's bounds count every entry, so the queue stays
//! within 512 entries and 4 MiB, and the shell's memory does not grow with time.
//!
//! In a file of its own so that no other test shares the process whose memory it measures.

mod support;

use std::time::{Duration, Instant};

use native_engine::channel::ChannelConfig;
use native_engine::schema::Event;
use native_engine::{Cause, Command, SupervisorEvent};
use native_surface::restart::Start;
use serde_json::json;
use support::*;

/// Resident memory of this process in KiB.
fn rss_kib() -> u64 {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0)
}

fn flood_without_polling(targets: u64, seconds: u64) {
    let fake = fake("good", &[]);
    let mut sup = supervisor(&fake);
    let host = sup.ensure_host(&slot(), Start::User).unwrap();
    for target in 1..=targets {
        sup.target_opened(host, target);
        sup.send(
            host,
            Command::Create { target, url: "http://a.test/".into(), nav: 1, cause: Cause::User, visible: true },
        );
    }
    let mut seen = Vec::new();
    until(&mut sup, Duration::from_secs(5), &mut seen, |events| {
        let loads = events.iter().filter(|e| matches!(e, SupervisorEvent::Event { event: Event::Load { .. }, .. }));
        (loads.count() as u64 == targets).then_some(())
    });
    let url = format!("http://a.test/{}", "x".repeat(8000));
    for target in 1..=targets {
        let line = format!(r#"{{"event":"url","target":{target},"gen":1,"url":"{url}"}}"#);
        sup.send(host, Command::Test(json!({"repeat": 1_000_000, "line": line})));
    }
    let before = sup.counters(host).unwrap();
    let rss_before = rss_kib();
    // The shell's thread is away: nothing polls.
    let mut peak = (0, 0);
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
        let (entries, bytes) = sup.waiting(host).unwrap();
        peak = (peak.0.max(entries), peak.1.max(bytes));
    }
    let after = sup.counters(host).unwrap();
    let grown = rss_kib().saturating_sub(rss_before);
    let replaced = after.latest_superseded - before.latest_superseded;
    let began = Instant::now();
    let taken = sup.poll().len();
    let poll = began.elapsed();
    eprintln!(
        "{targets} target(s), {seconds} s without a poll: queue peak {} entries / {} KiB, {replaced} entries replaced, \
         reader paused behind {} times, RSS +{} KiB; the next poll took {taken} events in {poll:?}",
        peak.0,
        peak.1 / 1024,
        after.read_pauses_behind - before.read_pauses_behind,
        grown
    );
    let config = ChannelConfig::default();
    assert!(peak.0 <= config.max_waiting, "{} entries", peak.0);
    // One entry over the bound at most: the reader checks before it takes a line.
    assert!(peak.1 <= config.max_waiting_bytes + config.max_line + 128, "{} bytes", peak.1);
    assert!(replaced <= config.max_waiting as u64, "{replaced} replaced while nothing polled");
    assert!(after.read_pauses_behind > before.read_pauses_behind, "the reader never waited for the shell");
    assert!(grown < 16 * 1024, "the shell grew {grown} KiB in {seconds} s");
    assert!(failed(&seen).is_none());
}

#[test]
fn the_queue_to_the_shell_is_bounded_while_the_shell_does_not_poll() {
    flood_without_polling(1, 5);
    flood_without_polling(8, 5);
}
