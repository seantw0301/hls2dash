//! Releases access units at playback speed.
//!
//! Upstream delivers ~10 s of media at once. Cut into 2-4 s segments and
//! published together, the live edge jumps and then stands still for 10 s, which
//! drains players that sit a few segments behind it. The pacer holds the units
//! and lets one GOP out at a time, so the edge moves evenly.

use crate::demux::AccessUnit;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Slack on top of one upstream segment before the backlog is let out early.
const EXTRA_LAG_MS: u64 = 4_000;

#[derive(Default)]
struct Gop {
    aus: Vec<AccessUnit>,
    ms: u64,
}

#[derive(Default)]
pub struct Pacer {
    gops: VecDeque<Gop>,
    buffered_ms: u64,
    /// Longest recent upstream segment: the backlog has to bridge one of them.
    upstream_ms: u64,
    next_due: Option<Instant>,
}

impl Pacer {
    /// Queues the units of one upstream segment.
    pub fn push(&mut self, aus: Vec<AccessUnit>) {
        let mut batch_ms = 0;
        for au in aus {
            let (sync, ms) = match &au {
                AccessUnit::VideoSample(s) => (s.is_sync, u64::from(s.duration)),
                _ => (false, 0),
            };
            if sync || self.gops.is_empty() {
                self.gops.push_back(Gop::default());
            }
            if let Some(gop) = self.gops.back_mut() {
                gop.ms += ms;
                gop.aus.push(au);
            }
            batch_ms += ms;
        }
        self.buffered_ms += batch_ms;
        // Follow longer segments at once, shorter ones slowly.
        self.upstream_ms = batch_ms.max(self.upstream_ms * 9 / 10);
    }

    /// When the next GOP should go out; `None` while nothing is queued.
    pub fn due(&self, now: Instant) -> Option<Instant> {
        self.gops.front()?;
        if self.buffered_ms > self.upstream_ms + EXTRA_LAG_MS {
            return Some(now);
        }
        Some(self.next_due.unwrap_or(now))
    }

    /// Takes the next GOP and schedules the one after it.
    pub fn pop(&mut self, now: Instant) -> Vec<AccessUnit> {
        let Some(gop) = self.gops.pop_front() else {
            return Vec::new();
        };
        self.buffered_ms = self.buffered_ms.saturating_sub(gop.ms);
        // Late upstream moves the schedule back instead of rushing to catch up.
        let base = self.next_due.map_or(now, |due| due.max(now));
        let early = self.next_due.is_some_and(|due| due > now);
        self.next_due = Some(if early { now } else { base } + Duration::from_millis(gop.ms));
        gop.aus
    }

    /// Drops everything queued (timeline restart).
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transmux::Sample;

    /// One upstream segment: `gops` GOPs of 92 frames, 40 ms each (3.68 s).
    fn segment(gops: usize) -> Vec<AccessUnit> {
        (0..gops * 92)
            .map(|i| AccessUnit::VideoSample(Sample::new(vec![0; 4], 40, i % 92 == 0, 0)))
            .collect()
    }

    /// Feeds one 11.04 s segment every `every_ms(i)`; returns release times.
    fn run(n: u64, arrive: impl Fn(u64) -> u64) -> (Vec<u64>, usize) {
        let t0 = Instant::now();
        let (mut p, mut out, mut i, mut units) = (Pacer::default(), Vec::new(), 0, 0);
        for ms in (0..n * 11_040 + 60_000).step_by(20) {
            let now = t0 + Duration::from_millis(ms);
            while i < n && arrive(i) <= ms {
                p.push(segment(3));
                i += 1;
            }
            while p.due(now).is_some_and(|d| d <= now) {
                units += p.pop(now).len();
                out.push(ms);
            }
        }
        (out, units)
    }

    #[test]
    fn bursts_leave_evenly_and_nothing_is_lost() {
        // Start-up burst of six segments, then one every 11.04 s with jitter.
        let (out, units) = run(40, |i| if i < 6 { i * 300 } else { (i - 5) * 11_040 + (i % 3) * 900 });
        assert_eq!(units, 40 * 3 * 92);
        let settled: Vec<u64> = out.windows(2).map(|w| w[1] - w[0]).skip(30).collect();
        assert!(settled.iter().all(|gap| (3_600..=4_700).contains(gap)), "{settled:?}");
    }

    #[test]
    fn startup_backlog_is_published_at_once() {
        let (out, _) = run(6, |_| 0);
        assert!(out.iter().filter(|ms| **ms == 0).count() >= 12, "{out:?}");
    }

    #[test]
    fn clear_forgets_the_schedule() {
        let mut p = Pacer::default();
        p.push(segment(3));
        p.clear();
        assert!(p.due(Instant::now()).is_none());
    }
}
