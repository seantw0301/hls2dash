//! Samples held back until both codec configurations are known.
//!
//! A CMAF generation needs the AVC and the AAC configuration. When upstream
//! loses one track, the other keeps arriving and nothing can be published, so
//! this buffer stays small and reports the stall once in a while.

use crate::demux::VIDEO_TRACK_ID;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use transmux::Sample;

/// Holds one upstream segment (~10 s) of a 12 Mbps channel.
const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Both configurations normally arrive with the first segment.
const WARN_AFTER: Duration = Duration::from_secs(10);
const WARN_EVERY: Duration = Duration::from_secs(300);

/// Memory one queued sample takes: AAC frames are about as small as their header.
fn cost(sample: &Sample) -> usize {
    sample.data.len() + std::mem::size_of::<(u32, Sample)>()
}

#[derive(Default)]
pub(super) struct StartupBuffer {
    /// Empty, or starting with a video sync sample.
    samples: VecDeque<(u32, Sample)>,
    bytes: usize,
    /// Samples dropped for lack of room since the last warning.
    dropped: u64,
    /// First sample that found no segmenter; survives `clear`, so an upstream
    /// that keeps reconnecting neither hides the stall nor repeats the warning.
    waiting_since: Option<Instant>,
    last_warned: Option<Instant>,
}

impl StartupBuffer {
    /// Queues one sample. Output starts on a video sync sample, so anything
    /// ahead of the first one is not kept.
    pub(super) fn push(&mut self, track_id: u32, sample: Sample, now: Instant) {
        self.waiting_since.get_or_insert(now);
        if self.samples.is_empty() && !is_video_sync(track_id, &sample) {
            return;
        }
        self.bytes += cost(&sample);
        self.samples.push_back((track_id, sample));
        while self.bytes > MAX_BYTES {
            self.drop_oldest_gop();
        }
    }

    fn drop_oldest_gop(&mut self) {
        let mut first = true;
        while let Some((track_id, sample)) = self.samples.front() {
            if !first && is_video_sync(*track_id, sample) {
                return;
            }
            first = false;
            self.bytes -= cost(sample);
            self.dropped += 1;
            self.samples.pop_front();
        }
    }

    /// Warns when output has been blocked for a while; returns whether it did.
    pub(super) fn report(&mut self, channel: &str, missing: &str, now: Instant) -> bool {
        let Some(since) = self.waiting_since else {
            return false;
        };
        let waited = now.saturating_duration_since(since);
        let recent = self
            .last_warned
            .is_some_and(|at| now.saturating_duration_since(at) < WARN_EVERY);
        if waited < WARN_AFTER || recent {
            return false;
        }
        warn!(
            channel,
            missing,
            waited_secs = waited.as_secs(),
            buffered_kb = self.bytes / 1024,
            dropped_samples = self.dropped,
            "no DASH output: codec configuration missing from upstream"
        );
        self.last_warned = Some(now);
        self.dropped = 0;
        true
    }

    /// Output can start: hands over the samples and ends the stall.
    pub(super) fn start(&mut self, channel: &str, now: Instant) -> VecDeque<(u32, Sample)> {
        let done = std::mem::take(self);
        if let (Some(since), Some(_)) = (done.waiting_since, done.last_warned) {
            info!(
                channel,
                waited_secs = now.saturating_duration_since(since).as_secs(),
                "DASH output resumed: both codec configurations present"
            );
        }
        done.samples
    }

    /// Drops the samples of an abandoned generation.
    pub(super) fn clear(&mut self) {
        self.samples = VecDeque::new();
        self.bytes = 0;
    }
}

fn is_video_sync(track_id: u32, sample: &Sample) -> bool {
    track_id == VIDEO_TRACK_ID && sample.is_sync
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::AUDIO_TRACK_ID;

    fn sample(len: usize, sync: bool) -> Sample {
        Sample::new(vec![0; len], 40, sync, 0)
    }

    #[test]
    fn audio_without_video_is_not_kept() {
        let mut b = StartupBuffer::default();
        for _ in 0..10_000 {
            b.push(AUDIO_TRACK_ID, sample(200, true), Instant::now());
        }
        assert_eq!((b.samples.len(), b.bytes), (0, 0));
    }

    #[test]
    fn video_without_audio_stays_within_the_limit() {
        let mut b = StartupBuffer::default();
        // 60 MB in 50-frame GOPs.
        for i in 0..6_000 {
            b.push(VIDEO_TRACK_ID, sample(10_000, i % 50 == 0), Instant::now());
            assert!(b.bytes <= MAX_BYTES);
        }
        assert!(b.bytes > MAX_BYTES / 2);
        assert_eq!(b.bytes, b.samples.iter().map(|(_, s)| cost(s)).sum::<usize>());
        assert!(b.samples.front().is_some_and(|(t, s)| is_video_sync(*t, s)));
        assert_eq!(b.dropped as usize + b.samples.len(), 6_000);
    }

    #[test]
    fn oversized_gop_is_dropped_whole() {
        let mut b = StartupBuffer::default();
        b.push(VIDEO_TRACK_ID, sample(1_000, true), Instant::now());
        b.push(VIDEO_TRACK_ID, sample(MAX_BYTES, false), Instant::now());
        assert_eq!((b.samples.len(), b.bytes, b.dropped), (0, 0, 2));
    }

    #[test]
    fn stall_is_reported_every_five_minutes_even_across_reconnects() {
        let mut b = StartupBuffer::default();
        let t0 = Instant::now();
        let mut warned_at = Vec::new();
        // 80 minutes at 25 samples per second, reconnecting every minute.
        for i in 0..80 * 60 * 25u64 {
            let now = t0 + Duration::from_millis(i * 40);
            if i % 1_500 == 0 {
                b.clear();
            }
            b.push(VIDEO_TRACK_ID, sample(10, i % 50 == 0), now);
            if b.report("cctv13", "audio", now) {
                warned_at.push(i / 25);
            }
        }
        assert_eq!(warned_at.len(), 16);
        assert_eq!(warned_at[..3], [10, 310, 610]);
    }

    #[test]
    fn normal_start_is_silent_and_a_later_stall_warns_again() {
        let mut b = StartupBuffer::default();
        let t0 = Instant::now();
        b.push(VIDEO_TRACK_ID, sample(10, true), t0);
        b.push(AUDIO_TRACK_ID, sample(10, true), t0);
        assert!(!b.report("c", "audio", t0 + Duration::from_secs(1)));
        assert_eq!(b.start("c", t0).len(), 2);
        assert!(!b.report("c", "audio", t0 + Duration::from_secs(60)));

        let t1 = t0 + Duration::from_secs(100);
        b.push(VIDEO_TRACK_ID, sample(10, true), t1);
        assert!(b.report("c", "audio", t1 + WARN_AFTER));
        b.start("c", t1 + WARN_AFTER);
        let t2 = t1 + Duration::from_secs(20);
        b.push(VIDEO_TRACK_ID, sample(10, true), t2);
        assert!(b.report("c", "audio", t2 + WARN_AFTER));
    }
}
