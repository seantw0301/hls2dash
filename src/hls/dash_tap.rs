//! DASH side of `output_mode: both`.
//!
//! The MPEG-TS session hands over each segment it already downloaded; a task of
//! its own remuxes them to CMAF. The hand-over never waits and never fails, so
//! trouble on the DASH side cannot disturb the MPEG-TS output.

use super::pacer::Pacer;
use super::pull::prepare_ts_bytes;
use crate::cache::RetentionRegistry;
use crate::config::{CacheConfig, RecoveryConfig};
use crate::dash::DashPackager;
use crate::demux::{AccessUnit, TsDemuxBridge};
use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// Segments waiting for the packager; one HLS start-up burst fits.
const QUEUE_DEPTH: usize = 16;

enum Event {
    Segment { ts: Vec<u8>, missed_ticks: u64 },
    Reset,
}

pub struct DashTap {
    channel: String,
    tx: mpsc::Sender<Event>,
    task: JoinHandle<()>,
    pending: std::sync::Mutex<Pending>,
}

/// What the packager has to be told before the next segment.
#[derive(Default)]
struct Pending {
    missed_ticks: u64,
    reset: bool,
}

fn ticks(secs: f64) -> u64 {
    (secs.max(0.1) * 1000.0).round() as u64
}

impl DashTap {
    pub fn spawn(
        channel: String,
        out_dir: PathBuf,
        cache: &CacheConfig,
        recovery: &RecoveryConfig,
        retention: Arc<RetentionRegistry>,
    ) -> Self {
        let mut cache = cache.clone();
        cache.window_segments = cache.dash_window_segments;
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let task = tokio::spawn(run(
            channel.clone(),
            out_dir,
            cache,
            recovery.clone(),
            retention,
            rx,
        ));
        Self {
            channel,
            tx,
            task,
            pending: Default::default(),
        }
    }

    /// Hands one HLS segment to the packager; drops it when the queue is full.
    pub fn segment(&self, ts: Vec<u8>, duration_secs: f64) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.reset {
            if self.tx.try_send(Event::Reset).is_err() {
                pending.missed_ticks += ticks(duration_secs);
                return;
            }
            *pending = Pending::default();
        }
        let missed_ticks = pending.missed_ticks;
        match self.tx.try_send(Event::Segment { ts, missed_ticks }) {
            Ok(()) => pending.missed_ticks = 0,
            Err(_) => {
                pending.missed_ticks += ticks(duration_secs);
                warn!(channel = %self.channel, "DASH packager behind or stopped; segment dropped");
            }
        }
    }

    /// Notes a segment that upstream never delivered.
    pub fn gap(&self, duration_secs: f64) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .missed_ticks += ticks(duration_secs);
    }

    /// Upstream timeline restarted: start a new CMAF generation.
    pub fn reset(&self) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).reset = true;
    }

    /// Stops the task after the queued segments are written.
    pub async fn close(self) {
        drop(self.tx);
        if let Err(err) = self.task.await {
            warn!(channel = %self.channel, "DASH packager task failed: {err:#}");
        }
    }
}

async fn run(
    channel: String,
    out_dir: PathBuf,
    cache: CacheConfig,
    recovery: RecoveryConfig,
    retention: Arc<RetentionRegistry>,
    mut rx: mpsc::Receiver<Event>,
) {
    let mut packager = match DashPackager::resume(
        out_dir,
        &cache,
        &channel,
        retention,
        recovery.dash_skip_to_keyframe,
    ) {
        Ok(p) => p,
        Err(err) => {
            warn!(channel = %channel, "DASH packager init failed: {err:#}");
            return;
        }
    };
    let mut demux = TsDemuxBridge::new();
    let mut pacer = Pacer::default();
    let mut fresh = true;
    info!(channel = %channel, "DASH remux started beside MPEG-TS");

    loop {
        let now = Instant::now();
        let due = pacer.due(now);
        let event = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(due.unwrap_or(now).into()), if due.is_some() => {
                let aus = pacer.pop(Instant::now());
                if let Err(err) = package(aus, &mut packager) {
                    warn!(channel = %channel, "DASH packaging failed, new generation: {err:#}");
                    packager.prepare_for_reconnect().await;
                    demux = TsDemuxBridge::new();
                    pacer.clear();
                }
                continue;
            }
            event = rx.recv() => event,
        };
        let Some(event) = event else { break };
        match event {
            Event::Reset => {
                // The first session always announces itself; nothing to drop yet.
                if !fresh {
                    packager.prepare_for_reconnect().await;
                    demux = TsDemuxBridge::new();
                    pacer.clear();
                }
            }
            Event::Segment { ts, missed_ticks } => {
                fresh = false;
                if missed_ticks > 0 {
                    packager.inject_gap(missed_ticks);
                }
                if demux.take_discontinuity() {
                    packager.begin_sync_recovery();
                }
                match prepare_ts_bytes(&ts, &recovery).and_then(|ts| demux.feed(&ts)) {
                    Ok(aus) => pacer.push(aus),
                    Err(err) => {
                        warn!(channel = %channel, "DASH remux failed, new generation: {err:#}");
                        packager.prepare_for_reconnect().await;
                        demux = TsDemuxBridge::new();
                        pacer.clear();
                    }
                }
            }
        }
    }

    pacer.push(demux.finish_segment().unwrap_or_default());
    while pacer.due(Instant::now()).is_some() {
        let _ = package(pacer.pop(Instant::now()), &mut packager);
    }
    packager.flush_tail();
    packager.finish().await;
}

fn package(aus: Vec<AccessUnit>, packager: &mut DashPackager) -> Result<()> {
    for au in aus {
        packager.handle_au(au)?;
    }
    Ok(())
}
