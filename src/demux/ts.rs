//! MPEG-TS → [`AccessUnit`] bridge for the CMAF packager.

use super::types::{AccessUnit, TIMESCALE};
use anyhow::Result;
use tracing::warn;
use transmux::{CodecConfig, DemuxEvent, Sample, StreamingTsDemux};

/// Media timescale used by TS video access units (90 kHz).
const VIDEO_TS_TIMESCALE: u32 = 90_000;

/// Incremental MPEG-TS demux that emits packager-ready access units.
///
/// Sample timing is rescaled to [`TIMESCALE`] (milliseconds) so
/// [`crate::dash::DashPackager`] can keep a single movie timescale.
///
/// Audio AAC frame duration (1024 @ 48 kHz = 21⅓ ms) does not divide evenly
/// into milliseconds. Truncating each frame to 21 ms drifts A/V by ~47 ms per
/// 3.68 s segment and becomes multi-second lip-sync error within minutes.
/// Remainders keep the long-term decode timeline aligned.
#[derive(Default)]
pub struct TsDemuxBridge {
    inner: StreamingTsDemux,
    video_pid_track: Option<u32>,
    audio_pid_track: Option<u32>,
    audio_sample_rate: u32,
    /// Sub-tick remainder for video duration rescale (90 kHz → ms).
    video_dur_rem: u64,
    /// Sub-tick remainder for audio duration rescale (sample_rate → ms).
    audio_dur_rem: u64,
    saw_discontinuity: bool,
}

impl TsDemuxBridge {
    /// Create an empty demuxer.
    pub fn new() -> Self {
        Self::default()
    }

    /// True if a TS discontinuity indicator was seen since last clear.
    pub fn take_discontinuity(&mut self) -> bool {
        let v = self.saw_discontinuity;
        self.saw_discontinuity = false;
        v
    }

    /// Feed arbitrary MPEG-TS bytes and drain completed access units.
    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<AccessUnit>> {
        self.inner.feed(data);
        let mut out = Vec::new();
        while let Some(ev) = self.inner.poll_event() {
            self.handle_event(ev, &mut out);
        }
        Ok(out)
    }

    /// Flush trailing partial access units at end of a `.ts` segment / session.
    pub fn finish_segment(&mut self) -> Result<Vec<AccessUnit>> {
        self.inner.finish();
        let mut out = Vec::new();
        while let Some(ev) = self.inner.poll_event() {
            self.handle_event(ev, &mut out);
        }
        Ok(out)
    }

    fn handle_event(&mut self, ev: DemuxEvent, out: &mut Vec<AccessUnit>) {
        match ev {
            DemuxEvent::TrackAdded(track) => match &track.spec.config {
                CodecConfig::Avc { .. } => {
                    self.video_pid_track = Some(track.spec.track_id);
                    out.push(AccessUnit::VideoConfig {
                        config: track.spec.config.clone(),
                    });
                }
                CodecConfig::Aac { sample_rate, .. } => {
                    self.audio_pid_track = Some(track.spec.track_id);
                    self.audio_sample_rate = (*sample_rate).max(1);
                    self.audio_dur_rem = 0;
                    out.push(AccessUnit::AudioConfig {
                        config: track.spec.config.clone(),
                    });
                }
                _ => {
                    warn!(
                        track_id = track.spec.track_id,
                        "skipping unsupported TS track"
                    );
                }
            },
            DemuxEvent::Sample { track_id, sample } => {
                if Some(track_id) == self.video_pid_track {
                    out.push(AccessUnit::VideoSample(rescale_sample(
                        sample,
                        VIDEO_TS_TIMESCALE,
                        TIMESCALE,
                        &mut self.video_dur_rem,
                    )));
                } else if Some(track_id) == self.audio_pid_track {
                    let from = self.audio_sample_rate.max(1);
                    out.push(AccessUnit::AudioSample(rescale_sample(
                        sample,
                        from,
                        TIMESCALE,
                        &mut self.audio_dur_rem,
                    )));
                }
            }
            DemuxEvent::Discontinuity { .. } => {
                self.saw_discontinuity = true;
                // New PCR/timeline — drop fractional carry so we do not stitch
                // pre-discontinuity remainder into the next generation.
                self.video_dur_rem = 0;
                self.audio_dur_rem = 0;
            }
            DemuxEvent::TrackUpdated(_)
            | DemuxEvent::Pcr(_)
            | DemuxEvent::TracksResolved => {}
            _ => {}
        }
    }
}

/// Rescale sample duration / composition offset into `to` timescale.
///
/// `dur_rem` carries the truncated fractional ticks so repeated AAC frames
/// average to the exact `1024/sample_rate` seconds instead of flooring forever.
fn rescale_sample(mut sample: Sample, from: u32, to: u32, dur_rem: &mut u64) -> Sample {
    if from == 0 || from == to {
        return sample;
    }
    sample.duration = rescale_u32_accum(sample.duration, from, to, dur_rem);
    // Composition offsets are rare on AAC; floor is acceptable (no long-run sum).
    sample.composition_offset = rescale_i32(sample.composition_offset, from, to);
    sample
}

fn rescale_u32_accum(ticks: u32, from: u32, to: u32, rem: &mut u64) -> u32 {
    let from = u64::from(from.max(1));
    let num = u64::from(ticks) * u64::from(to) + *rem;
    let out = num / from;
    *rem = num % from;
    // Keep duration ≥1 tick when the source had a positive duration so the
    // segmenter never sees zero-length samples. The borrowed remainder still
    // preserves long-term average rate.
    if ticks > 0 {
        out.max(1) as u32
    } else {
        out as u32
    }
}

fn rescale_i32(ticks: i32, from: u32, to: u32) -> i32 {
    let from = i64::from(from.max(1));
    ((i64::from(ticks) * i64::from(to)) / from) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_48k_duration_no_long_term_drift() {
        // 1024 PCM samples/frame @ 48 kHz → exactly 64/3 ms.
        let mut rem = 0u64;
        let mut sum = 0u64;
        let frames = 480; // 10.24 s of audio
        for _ in 0..frames {
            sum += u64::from(rescale_u32_accum(1024, 48_000, 1_000, &mut rem));
        }
        let expected_ms = (frames * 1024 * 1000) / 48_000; // exact integer: 10240
        assert_eq!(sum, expected_ms as u64);
        assert_eq!(rem, 0);
    }

    #[test]
    fn floor_without_remainder_drifts() {
        let frames = 173usize;
        let floored = frames * ((1024u64 * 1000) / 48_000) as usize; // 21 * 173
        let exact = (frames * 1024 * 1000) / 48_000;
        assert!(exact > floored);
        assert_eq!(floored, 3633);
    }
}
