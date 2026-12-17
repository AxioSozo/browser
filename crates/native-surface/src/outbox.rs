//! Ordered, bounded send queue for one channel direction (contract §5.1, §7.4).
//!
//! The shell never blocks on a host: a send that finds the host's queue full is kept and
//! retried in order on the next flush. Sequence numbers are assigned only when a message
//! is really sent, so a failed send never burns one, and they never wrap (u64, checked).
//! BEGIN_FRAMEs for the same target coalesce: only the newest tick waits (keeping a
//! pending REPAINT flag). A host that does not drain `max_queued` messages fails the
//! channel ("host_not_draining"), like any other misbehaving host.

use std::collections::VecDeque;

use crate::state::Failure;
use crate::wire::{Msg, BEGIN_FRAME_REPAINT};

/// What the transport did with one send attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attempt {
    Sent,
    /// The peer's queue is full (Mach MACH_SEND_TIMED_OUT, EAGAIN): retry later. The
    /// transport has already reclaimed any right or descriptor it tried to send.
    Full,
    /// The channel is broken (dead port, EPIPE, refused).
    Failed(&'static str),
}

#[derive(Debug)]
pub struct Outbox {
    last_seq: u64,
    queue: VecDeque<Msg>,
    max_queued: usize,
    /// Messages that waited at least once.
    pub deferred: u64,
    /// BEGIN_FRAMEs replaced by a newer one while waiting.
    pub coalesced: u64,
}

impl Outbox {
    pub fn new(max_queued: usize) -> Outbox {
        Outbox { last_seq: 0, queue: VecDeque::new(), max_queued, deferred: 0, coalesced: 0 }
    }

    /// Sequence number of the last message sent (0 before the first).
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Sends `msg` after everything already waiting. `send(seq, msg)` encodes with `seq`
    /// and attempts one non-blocking send.
    pub fn push(&mut self, msg: Msg, send: impl FnMut(u64, &Msg) -> Attempt) -> Result<(), Failure> {
        if let Msg::BeginFrame(tick) = &msg {
            let waiting = self.queue.iter_mut().find_map(|queued| match queued {
                Msg::BeginFrame(old) if old.target == tick.target => Some(old),
                _ => None,
            });
            if let Some(old) = waiting {
                let repaint = old.flags & BEGIN_FRAME_REPAINT;
                *old = tick.clone();
                old.flags |= repaint;
                self.coalesced += 1;
                return Ok(());
            }
        }
        if self.queue.len() >= self.max_queued {
            return Err(Failure("host_not_draining"));
        }
        self.queue.push_back(msg);
        self.flush(send)
    }

    /// Sends waiting messages in order until the peer is full.
    pub fn flush(&mut self, mut send: impl FnMut(u64, &Msg) -> Attempt) -> Result<(), Failure> {
        while let Some(msg) = self.queue.front() {
            let seq = self.last_seq.checked_add(1).ok_or(Failure("seq_exhausted"))?;
            match send(seq, msg) {
                Attempt::Sent => {
                    self.last_seq = seq;
                    self.queue.pop_front();
                }
                Attempt::Full => {
                    self.deferred += 1;
                    return Ok(());
                }
                Attempt::Failed(reason) => return Err(Failure(reason)),
            }
        }
        Ok(())
    }
}
