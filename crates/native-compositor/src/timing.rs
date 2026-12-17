//! Presentation timing: per frame, the time from the surface thread receiving FRAME to the
//! backend's presentation callback for the transaction that first showed it (input for the
//! later T3 and latency gates).

/// Samples kept (the most recent).
pub const SAMPLES: usize = 4096;

#[derive(Clone, Debug, Default)]
pub struct Timing {
    samples: Vec<u64>,
    next: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    pub count: usize,
    pub p50_us: f64,
    pub p90_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
}

impl Timing {
    pub fn record(&mut self, receive_ns: u64, presented_ns: u64) {
        let sample = presented_ns.saturating_sub(receive_ns);
        if self.samples.len() < SAMPLES {
            self.samples.push(sample);
        } else {
            self.samples[self.next] = sample;
            self.next = (self.next + 1) % SAMPLES;
        }
    }
    pub fn samples(&self) -> &[u64] {
        &self.samples
    }
    pub fn summary(&self) -> Summary {
        if self.samples.is_empty() {
            return Summary::default();
        }
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize] as f64 / 1000.0;
        Summary { count: sorted.len(), p50_us: at(0.5), p90_us: at(0.9), p99_us: at(0.99), max_us: at(1.0) }
    }
}

impl Summary {
    pub fn json(&self) -> String {
        format!(
            "{{\"count\":{},\"p50_us\":{:.1},\"p90_us\":{:.1},\"p99_us\":{:.1},\"max_us\":{:.1}}}",
            self.count, self.p50_us, self.p90_us, self.p99_us, self.max_us
        )
    }
}
