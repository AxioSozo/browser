//! Per-period CPU cap for a real-time thread that does host-triggered work (contract §7.4).
//!
//! A display-link style thread (Mach time-constraint policy on macOS) preempts every
//! ordinary thread. If it also receives messages, a flood keeps it running; the kernel's
//! fail-safe demotes it only after a long stretch. The thread therefore charges its own
//! CPU time per period and, once the period's budget is used, sleeps to the next period
//! boundary: whatever arrives, it never uses more than `budget / period` of a core.

#[derive(Clone, Copy, Debug)]
pub struct CpuCap {
    period_ns: u64,
    budget_ns: u64,
    period_start_ns: u64,
    cpu_at_start_ns: u64,
    /// Periods in which the budget ran out (the thread slept early).
    pub throttled: u64,
}

impl CpuCap {
    /// `budget_ns` of thread CPU time per `period_ns` of wall time, starting now.
    pub fn new(period_ns: u64, budget_ns: u64, now_ns: u64, thread_cpu_ns: u64) -> CpuCap {
        assert!(period_ns > 0 && budget_ns <= period_ns);
        CpuCap { period_ns, budget_ns, period_start_ns: now_ns, cpu_at_start_ns: thread_cpu_ns, throttled: 0 }
    }

    /// Call after each unit of work with the current time and the thread's CPU clock.
    /// `Some(deadline)`: the budget of this period is spent; sleep until `deadline` (the
    /// next period's start) before doing more.
    pub fn charge(&mut self, now_ns: u64, thread_cpu_ns: u64) -> Option<u64> {
        if now_ns >= self.period_start_ns + self.period_ns {
            let periods = (now_ns - self.period_start_ns) / self.period_ns;
            self.period_start_ns += periods * self.period_ns;
            self.cpu_at_start_ns = thread_cpu_ns;
        }
        if thread_cpu_ns.saturating_sub(self.cpu_at_start_ns) < self.budget_ns {
            return None;
        }
        self.throttled += 1;
        let next = self.period_start_ns + self.period_ns;
        self.period_start_ns = next;
        self.cpu_at_start_ns = thread_cpu_ns;
        Some(next)
    }

    /// Largest CPU share this cap allows.
    pub fn share(&self) -> f64 {
        self.budget_ns as f64 / self.period_ns as f64
    }
}
