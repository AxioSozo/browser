//! Re-verification of fix round 2 (docs/native/reviews/surface-v2-fix2-verify.md), Linux
//! transport: the library cap under a real flood. `tests/fix2_linux.rs` drives the cap
//! with a closed peer (every receive returns at once without a message); here a sender
//! thread floods valid datagrams and nothing but `ShellSocket::receive` bounds the loop
//! (no receiver, so no message budget ends the flood).
#![cfg(target_os = "linux")]

use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use native_surface::fd::*;
use native_surface::wire::*;

#[test]
#[cfg_attr(
    not(feature = "timing-tests"),
    ignore = "timing-sensitive (thread CPU share against the wall clock): cargo test -p native-surface --features timing-tests"
)]
fn the_cap_bounds_a_loop_that_reads_a_real_flood() {
    const PERIOD: u64 = 8_333_333;
    const BUDGET: u64 = 200_000; // 2.4%
    let (shell_end, host_end) = socketpair().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let sender = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut seq = 0u64;
            while !stop.load(Ordering::Relaxed) {
                seq += 1;
                let beat = Msg::Heartbeat(Heartbeat { sequence: seq, host_time_ns: 0 });
                if send_timeout(host_end.as_raw_fd(), encode(seq, &beat).unwrap().as_bytes(), &[], 20).is_err() {
                    seq -= 1;
                }
            }
        })
    };
    let mut socket = ShellSocket::new(shell_end, std::process::id(), PERIOD, BUDGET);
    let (start, cpu_start) = (now_ns(), thread_cpu_ns());
    let (mut messages, mut empty, mut other) = (0u64, 0u64, 0u64);
    while now_ns() - start < 1_000_000_000 {
        match socket.receive(true) {
            Received::Message { .. } => messages += 1,
            Received::WouldBlock => empty += 1,
            _ => other += 1,
        }
    }
    let share = (thread_cpu_ns() - cpu_start) as f64 / (now_ns() - start) as f64;
    stop.store(true, Ordering::Relaxed);
    drop(socket);
    sender.join().unwrap();
    println!(
        "{{\"messages\":{messages},\"empty\":{empty},\"other\":{other},\"share\":{share:.4},\"cap_share\":{:.4}}}",
        BUDGET as f64 / PERIOD as f64
    );
    assert!(messages > 100, "the flood did not reach the loop");
    assert_eq!(other, 0);
    assert!(share < 0.10, "a flooded receive loop used {:.1}% of a core against a 2.4% cap", share * 100.0);
}
