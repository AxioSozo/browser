//! Latency samples and nearest-rank percentiles for the bench (no external deps).

#[derive(Clone, Debug, Default)]
pub struct Samples {
    values: Vec<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    pub count: usize,
    pub mean: f64,
    pub p50: u64,
    pub p90: u64,
    pub p99: u64,
    pub p999: u64,
    pub max: u64,
}

impl Samples {
    pub fn with_capacity(capacity: usize) -> Self {
        Samples { values: Vec::with_capacity(capacity) }
    }

    pub fn push(&mut self, value: u64) {
        self.values.push(value);
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn summary(&self) -> Summary {
        if self.values.is_empty() {
            return Summary::default();
        }
        let mut sorted = self.values.clone();
        sorted.sort_unstable();
        let rank = |q: f64| -> u64 {
            // Nearest rank: the smallest value with at least q of the samples <= it.
            let index = ((q * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len()) - 1;
            sorted[index]
        };
        Summary {
            count: sorted.len(),
            mean: sorted.iter().map(|v| *v as f64).sum::<f64>() / sorted.len() as f64,
            p50: rank(0.50),
            p90: rank(0.90),
            p99: rank(0.99),
            p999: rank(0.999),
            max: *sorted.last().unwrap(),
        }
    }
}

impl Summary {
    /// `{"count":..,"mean_us":..,"p50_us":..,...}` from nanosecond samples.
    pub fn json_us(&self) -> String {
        let us = |ns: u64| ns as f64 / 1000.0;
        format!(
            "{{\"count\":{},\"mean_us\":{:.2},\"p50_us\":{:.2},\"p90_us\":{:.2},\"p99_us\":{:.2},\"p999_us\":{:.2},\"max_us\":{:.2}}}",
            self.count,
            self.mean / 1000.0,
            us(self.p50),
            us(self.p90),
            us(self.p99),
            us(self.p999),
            us(self.max)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank() {
        let mut samples = Samples::default();
        for value in 1..=100 {
            samples.push(value);
        }
        let summary = samples.summary();
        assert_eq!(summary.p50, 50);
        assert_eq!(summary.p99, 99);
        assert_eq!(summary.max, 100);
    }
}
