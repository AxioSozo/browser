//! Window-test evidence for two documents with independent 250 ms clocks.
//! Inputs are already bound to the right tab, generation and presentation.
use super::Motion;

#[derive(Clone, Copy)]
struct Sequence {
    pages: [Motion; 2],
    frames: [u64; 2], // zero for the WebKit layer with no surface frame id
    shown: i64,
    tick: u64,
    matches: u32,
}

#[derive(Default)]
pub struct PairClock {
    // Requiring both pages to change parity preserves their XOR forever.
    // The two independent pre-split observations cannot choose that XOR.
    // Give each observed phase one joint, non-counting starting point.
    sequences: [Option<Sequence>; 2],
}

impl PairClock {
    pub fn is_empty(&self) -> bool {
        self.sequences.iter().all(Option::is_none)
    }

    pub fn counts(&self) -> [u32; 2] {
        self.sequences.map(|s| s.map_or(0, |v| v.matches))
    }

    pub fn observe(
        &mut self,
        pages: [Motion; 2],
        frames: [u64; 2],
        shown: i64,
        tick: u64,
    ) -> Result<u32, &'static str> {
        if shown <= 0 || tick == 0 || frames == [0, 0] {
            return Err("unpresented pair");
        }
        let ids = pages.map(|p| p.document);
        if ids.contains(&0) || ids[0] == ids[1] {
            return Err("expected two distinct live documents");
        }
        for previous in self.sequences.iter().flatten() {
            if previous.pages.map(|p| p.document) != ids
                || previous.frames.map(|n| n == 0) != frames.map(|n| n == 0)
            {
                return Err("document or engine changed during paired observation");
            }
        }
        let phase = ((pages[0].counter ^ pages[1].counter) & 1) as usize;
        let sequence = &mut self.sequences[phase];
        let mut matches = 0;
        if let Some(previous) = sequence {
            if shown <= previous.shown
                || tick <= previous.tick
                || (0..2).any(|i| {
                    !pages[i].advances(previous.pages[i])
                        || (frames[i] != 0 && frames[i] <= previous.frames[i])
                })
            {
                return Ok(previous.matches);
            }
            matches = previous.matches + 1;
        }
        *sequence = Some(Sequence {
            pages,
            frames,
            shown,
            tick,
            matches,
        });
        // The caller must reach three in ONE sequence, never the sum.
        Ok(matches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(a: u64, b: u64) -> [Motion; 2] {
        let page = |document, counter| Motion {
            document,
            counter,
            frames: 10 * counter,
            hidden: 0,
        };
        [page(1, a), page(2, b)]
    }

    #[test]
    fn short_phase_then_aligned_timers_require_three_new_dual_changes() {
        let mut clock = PairClock::default();
        let mut old = pair(1, 1);
        let mut fixed_count = 0;
        for (tick, (a, b, expected)) in [
            (2, 2, 0),
            (3, 3, 1),
            (4, 5, 0),
            (5, 6, 1),
            (6, 7, 2),
            (7, 8, 3),
        ]
        .into_iter()
        .enumerate()
        {
            let pages = pair(a, b);
            if (0..2).all(|i| pages[i].advances(old[i])) {
                old = pages;
                fixed_count += 1;
            }
            let n = tick as u64 + 1;
            assert_eq!(clock.observe(pages, [n, n], n as i64, n), Ok(expected));
        }
        assert_eq!(fixed_count, 2);
        assert_eq!(clock.counts(), [1, 3]);
    }

    #[test]
    fn either_phase_can_finish_and_a_single_jitter_frame_cannot_reset_it() {
        for offset in 0..=1 {
            let mut clock = PairClock::default();
            for n in 1..=4 {
                let b = n + offset;
                assert_eq!(
                    clock.observe(pair(n, b), [0, n], 2 * n as i64, 2 * n),
                    Ok(n as u32 - 1)
                );
                if n == 2 {
                    assert_eq!(clock.observe(pair(n, b + 1), [0, n + 1], 5, 5), Ok(0));
                }
            }
        }
    }

    #[test]
    fn neither_phase_can_count_stale_content_or_an_old_transaction() {
        for stalled in 0..6 {
            let mut clock = PairClock::default();
            for n in 1..=20 {
                let mut pages = pair(n, n);
                let mut frames = [n, n];
                let (mut shown, mut tick) = (n as i64, n);
                match stalled {
                    0 => pages[0].counter = 1,
                    1 => pages[1].frames = 10,
                    2 => frames[0] = 1,
                    3 => frames[1] = 1,
                    4 => shown = 1,
                    _ => tick = 1,
                }
                assert_eq!(clock.observe(pages, frames, shown, tick), Ok(0));
            }
        }
    }

    #[test]
    fn two_partial_sequences_do_not_combine() {
        let mut clock = PairClock::default();
        assert!(clock.is_empty());
        for n in 1..=6 {
            let a = 2 * n + n / 2;
            let b = a + n % 2;
            let count = clock.observe(pair(a, b), [n, n], n as i64, n).unwrap();
            assert!(count < 3);
            assert!(!clock.is_empty());
        }
        assert_eq!(clock.counts(), [2, 2]);
    }

    #[test]
    fn different_phase_cannot_hide_a_reload_or_engine_switch() {
        let mut clock = PairClock::default();
        assert_eq!(clock.observe(pair(1, 1), [1, 1], 1, 1), Ok(0));
        let mut swapped = pair(2, 3);
        swapped[1].document = 3;
        assert!(clock.observe(swapped, [2, 2], 2, 2).is_err());
        assert!(clock.observe(pair(2, 3), [2, 0], 2, 2).is_err());
    }
}
