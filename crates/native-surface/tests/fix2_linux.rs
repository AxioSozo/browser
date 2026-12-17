//! Fix round 2 (docs/native/reviews/surface-v2-fix-verify.md, the CPU cap left to callers):
//! on Linux the per-channel cap lives in the library's `ShellSocket` and is charged on
//! every receive.
#![cfg(target_os = "linux")]

use native_surface::fd::*;

/// A loop that calls `receive` as fast as it can (the peer is gone, so each call returns
/// at once) uses about the budget's share of a core: the cap is the socket's, not the
/// caller's.
#[test]
#[cfg_attr(
    not(feature = "timing-tests"),
    ignore = "timing-sensitive (thread CPU share against the wall clock): cargo test -p native-surface --features timing-tests"
)]
fn receive_enforces_the_cpu_cap() {
    const PERIOD: u64 = 8_333_333;
    const BUDGET: u64 = 200_000; // 2.4%
    let (shell_end, host_end) = socketpair().unwrap();
    drop(host_end);
    let mut socket = ShellSocket::new(shell_end, std::process::id(), PERIOD, BUDGET);
    let (start, cpu_start) = (now_ns(), thread_cpu_ns());
    let mut calls = 0u64;
    while now_ns() - start < 300_000_000 {
        assert!(matches!(socket.receive(true), Received::Closed));
        calls += 1;
    }
    let share = (thread_cpu_ns() - cpu_start) as f64 / (now_ns() - start) as f64;
    println!(
        "{{\"calls\":{calls},\"share\":{share:.4},\"cap_share\":{:.4},\"throttled\":{}}}",
        socket.cap_share(),
        socket.throttled()
    );
    assert!(socket.throttled() > 0, "the cap never throttled a busy loop");
    assert!(
        share < 0.10,
        "a busy receive loop used {:.1}% of a core against a {:.1}% cap",
        share * 100.0,
        socket.cap_share() * 100.0
    );
}
