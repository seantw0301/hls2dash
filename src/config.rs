use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// Egress mode: DASH, continuous MPEG-TS, or both from a single HLS pull.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OutputMode {
    #[default]
    Dash,
    Mpegts,
    /// MPEG-TS on `/mpegts` plus DASH remuxed aside under `{cache.dir}/dash`.
    Both,
}

impl OutputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            OutputMode::Dash => "dash",
            OutputMode::Mpegts => "mpegts",
            OutputMode::Both => "both",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// Listen / bind for HTTP egress (DASH or MPEG-TS).
    pub dash: DashConfig,
    pub cache: CacheConfig,
    /// `dash`, `mpegts` or `both`.
    #[serde(default)]
    pub output_mode: OutputMode,
    /// MPEG-TS streamer knobs (used when `output_mode: mpegts`).
    #[serde(default)]
    pub mpegts: MpegTsConfig,
    /// Global pull reconnect delay (seconds) for every channel.
    #[serde(default = "default_reconnect_secs")]
    pub reconnect_secs: u64,
    /// Rolling file logs: `dir` (default `./logs`) and `retain_days` (default 3).
    #[serde(default)]
    pub logging: fleet_logging::LoggingConfig,
    /// Frame-loss recovery and safe-cache retention knobs.
    #[serde(default)]
    pub recovery: RecoveryConfig,
    /// Embedded source_server (HLS + edge push for the P2P fleet).
    #[serde(default)]
    pub source: SourceConfig,
    #[serde(default)]
    pub pull: Vec<PullSource>,
}

/// Embedded source_server: channels come from `pull`, everything else (ports,
/// push token, permission) from a normal source_server YAML file.
#[derive(Debug, Clone, Deserialize)]
pub struct SourceConfig {
    #[serde(default)]
    pub enable: bool,
    /// source_server config path; its `channels:` may be an empty list.
    #[serde(default = "default_source_config")]
    pub config: PathBuf,
}

impl Default for SourceConfig {
    fn default() -> Self {
        Self {
            enable: false,
            config: default_source_config(),
        }
    }
}

fn default_source_config() -> PathBuf {
    PathBuf::from("source.yaml")
}

/// Frame-loss recovery and cache retention settings.
#[derive(Debug, Clone, Deserialize)]
pub struct RecoveryConfig {
    /// Per-segment HTTP fetch retries before skip/fail.
    #[serde(default = "default_segment_fetch_retries")]
    pub segment_fetch_retries: u32,
    /// Delay between segment fetch retries (milliseconds).
    #[serde(default = "default_segment_fetch_retry_ms")]
    pub segment_fetch_retry_ms: u64,
    /// Skip missing segments instead of aborting the pull session.
    #[serde(default = "default_true")]
    pub skip_missing_segments: bool,
    /// Resync MPEG-TS packets on sync-byte loss instead of truncating.
    #[serde(default = "default_true")]
    pub ts_resync_packets: bool,
    /// DASH: drop samples until the next video keyframe after push failure.
    #[serde(default = "default_true")]
    pub dash_skip_to_keyframe: bool,
    /// Extra segments kept below the egress watermark before prune/janitor delete.
    #[serde(default = "default_retention_grace_segments")]
    pub retention_grace_segments: u64,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            segment_fetch_retries: default_segment_fetch_retries(),
            segment_fetch_retry_ms: default_segment_fetch_retry_ms(),
            skip_missing_segments: true,
            ts_resync_packets: true,
            dash_skip_to_keyframe: true,
            retention_grace_segments: default_retention_grace_segments(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DashConfig {
    pub listen: String,
    pub port: u16,
}

/// Continuous `/live/<channel>/mpegts` settings (aligned with trans_server).
#[derive(Debug, Clone, Deserialize)]
pub struct MpegTsConfig {
    /// Segments withheld from live edge when a client joins / catches up.
    /// Acts as the primary jitter buffer against delayed HLS arrivals.
    #[serde(default = "default_live_holdback_segments")]
    pub live_holdback_segments: u64,
    /// Do not open `/mpegts` until at least this many stitched segments exist.
    #[serde(default = "default_min_buffer_segments")]
    pub min_buffer_segments: u64,
    /// `min_buffer` for AvRelay proto clients (`X-AvRelay-Proto: 1`).
    #[serde(default = "default_proto_min_buffer_segments")]
    pub proto_min_buffer_segments: u64,
    /// If client falls more than this many segments behind safe edge, jump forward.
    #[serde(default = "default_max_segment_lag")]
    pub max_segment_lag: u64,
    /// Per-client outbound chunk queue depth (backpressure).
    #[serde(default = "default_mpegts_send_queue")]
    pub send_queue: usize,
    /// Cache poll interval while waiting for the next segment.
    #[serde(default = "default_mpegts_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// Pace HTTP egress at ~1× media realtime (uses EXTINF / stored duration).
    #[serde(default = "default_true")]
    pub pace_egress: bool,
    /// Sub-chunk interval for smooth paced egress (milliseconds).
    #[serde(default = "default_egress_chunk_ms")]
    pub egress_chunk_ms: u64,
    /// Playlist poll factor vs TARGETDURATION when filling the buffer (smaller = more aggressive).
    #[serde(default = "default_ingest_poll_factor")]
    pub ingest_poll_factor: f64,
}

impl Default for MpegTsConfig {
    fn default() -> Self {
        Self {
            live_holdback_segments: default_live_holdback_segments(),
            min_buffer_segments: default_min_buffer_segments(),
            proto_min_buffer_segments: default_proto_min_buffer_segments(),
            max_segment_lag: default_max_segment_lag(),
            send_queue: default_mpegts_send_queue(),
            poll_interval_secs: default_mpegts_poll_interval_secs(),
            pace_egress: true,
            egress_chunk_ms: default_egress_chunk_ms(),
            ingest_poll_factor: default_ingest_poll_factor(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CacheConfig {
    pub dir: PathBuf,
    #[serde(default = "default_segment_duration")]
    pub segment_duration_secs: f64,
    #[serde(default = "default_window_segments")]
    pub window_segments: usize,
    /// MPD window for `output_mode: both` (DASH segments are cut on keyframes,
    /// so they run longer than `segment_duration_secs`).
    #[serde(default = "default_dash_window_segments")]
    pub dash_window_segments: usize,
    /// Soft TTL hint for janitor; always clamped by [`Self::max_retain_secs`].
    /// Default **900** when omitted (same as max_retain).
    #[serde(default = "default_ttl_secs")]
    pub ttl_secs: Option<u64>,
    /// Hard ceiling for on-disk segment age (seconds). Default **900** (15 minutes).
    /// Janitor deletes any segment older than this even if retention watermarks
    /// would otherwise protect it — prevents unbounded cache growth.
    #[serde(default = "default_max_retain_secs")]
    pub max_retain_secs: u64,
    #[serde(default = "default_cleanup_interval_secs")]
    pub cleanup_interval_secs: u64,
    /// Opt-in re-encode for upstream GOP that cannot meet 2s keyframe cuts.
    /// `off` (default) = passthrough; `force_2s_gop` = ffmpeg/libx264 keyint=fps×2.
    #[serde(default = "default_reencode_profile")]
    pub reencode_profile: ReencodeProfile,
}

/// Ingest re-encode profile (Phase 4). Default remains passthrough.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReencodeProfile {
    #[default]
    Off,
    Force2sGop,
}

fn default_reencode_profile() -> ReencodeProfile {
    ReencodeProfile::Off
}

impl CacheConfig {
    /// Live window duration in seconds (`window_segments × segment_duration`).
    pub fn window_secs(&self) -> u64 {
        (self.window_segments as f64 * self.segment_duration_secs)
            .ceil()
            .max(1.0) as u64
    }

    /// Effective TTL used by the janitor.
    ///
    /// Defaults to [`default_ttl_secs`] (900), optional `ttl_secs` may raise it,
    /// but **never** exceeds [`Self::max_retain_secs`].
    pub fn effective_ttl_secs(&self) -> u64 {
        let cap = self.max_retain_secs.max(1);
        let desired = match self.ttl_secs {
            Some(t) => t.max(1),
            None => default_ttl_secs().unwrap_or(900),
        };
        desired.min(cap)
    }
}

/// Pull one remote HLS playlist and publish under `/live/<channel>/…`.
#[derive(Debug, Clone, Deserialize)]
pub struct PullSource {
    /// Source HLS URL (path segments like `sh_012` are origin-only, not the play name).
    pub url: String,
    /// Playback channel name (path segment under `/live/<channel>/…`).
    /// Independent of the origin URL path — e.g. url `…/sh_012/…` → channel `cctv1`.
    pub channel: String,
    #[serde(default = "default_enable")]
    pub enable: bool,
}

fn default_enable() -> bool {
    true
}

fn default_segment_duration() -> f64 {
    2.0
}

fn default_window_segments() -> usize {
    // 150 × 2s = 300s live MPD window (must stay ≤ max_retain_secs).
    150
}

fn default_dash_window_segments() -> usize {
    60
}

fn default_ttl_secs() -> Option<u64> {
    Some(900)
}

fn default_max_retain_secs() -> u64 {
    900
}

fn default_cleanup_interval_secs() -> u64 {
    30
}

fn default_reconnect_secs() -> u64 {
    3
}

fn default_live_holdback_segments() -> u64 {
    6
}

fn default_min_buffer_segments() -> u64 {
    3
}

fn default_proto_min_buffer_segments() -> u64 {
    2
}

fn default_max_segment_lag() -> u64 {
    10
}

fn default_mpegts_send_queue() -> usize {
    32
}

fn default_mpegts_poll_interval_secs() -> u64 {
    2
}

fn default_true() -> bool {
    true
}

fn default_ingest_poll_factor() -> f64 {
    0.25
}

fn default_egress_chunk_ms() -> u64 {
    250
}

fn default_segment_fetch_retries() -> u32 {
    2
}

fn default_segment_fetch_retry_ms() -> u64 {
    200
}

fn default_retention_grace_segments() -> u64 {
    2
}

impl Config {
    /// Load and validate configuration from a YAML file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let cfg: Config = serde_yaml::from_str(&raw)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if !(self.cache.segment_duration_secs.is_finite() && self.cache.segment_duration_secs > 0.0)
        {
            bail!("cache.segment_duration_secs must be > 0");
        }
        if self.cache.window_segments == 0 {
            bail!("cache.window_segments must be >= 1");
        }
        if self.cache.dash_window_segments == 0 {
            bail!("cache.dash_window_segments must be >= 1");
        }
        if self.source.enable && !self.is_dash() {
            bail!("source.enable needs output_mode: dash or both");
        }
        if self.cache.max_retain_secs == 0 {
            bail!("cache.max_retain_secs must be >= 1");
        }
        if self.cache.cleanup_interval_secs == 0 {
            bail!("cache.cleanup_interval_secs must be >= 1");
        }
        if self.reconnect_secs == 0 {
            bail!("reconnect_secs must be >= 1");
        }
        let window_secs = self.cache.window_secs();
        if window_secs > self.cache.max_retain_secs {
            bail!(
                "cache window is {window_secs}s (window_segments×segment_duration) but \
                 max_retain_secs is {}; reduce window or raise max_retain_secs",
                self.cache.max_retain_secs
            );
        }
        if let Some(ttl) = self.ttl_secs_opt() {
            if ttl == 0 {
                bail!("cache.ttl_secs must be >= 1 when set");
            }
            if ttl > self.cache.max_retain_secs {
                bail!(
                    "cache.ttl_secs ({ttl}) exceeds max_retain_secs ({})",
                    self.cache.max_retain_secs
                );
            }
        }
        if matches!(self.cache.reencode_profile, ReencodeProfile::Force2sGop) {
            tracing::warn!(
                "cache.reencode_profile=force_2s_gop is configured (opt-in Phase 4); \
                 passthrough remains preferred when upstream GOP can be fixed — see doc/gop_origin_runbook.md"
            );
        }
        if self.mpegts.live_holdback_segments == 0 {
            bail!("mpegts.live_holdback_segments must be >= 1");
        }
        if self.mpegts.min_buffer_segments == 0 {
            bail!("mpegts.min_buffer_segments must be >= 1");
        }
        if self.mpegts.proto_min_buffer_segments == 0 {
            bail!("mpegts.proto_min_buffer_segments must be >= 1");
        }
        if self.mpegts.max_segment_lag == 0 {
            bail!("mpegts.max_segment_lag must be >= 1");
        }
        if self.mpegts.send_queue == 0 {
            bail!("mpegts.send_queue must be >= 1");
        }
        if self.mpegts.poll_interval_secs == 0 {
            bail!("mpegts.poll_interval_secs must be >= 1");
        }
        if !(self.mpegts.ingest_poll_factor.is_finite() && self.mpegts.ingest_poll_factor > 0.0) {
            bail!("mpegts.ingest_poll_factor must be > 0");
        }

        let mut seen = std::collections::HashSet::new();
        for (i, src) in self.pull.iter().enumerate() {
            if src.channel.trim().is_empty() {
                bail!("pull[{i}].channel must not be empty");
            }
            if !is_safe_channel(&src.channel) {
                bail!("pull[{i}].channel has invalid characters: {}", src.channel);
            }
            if !seen.insert(src.channel.clone()) {
                bail!("duplicate pull channel '{}'", src.channel);
            }
            if src.url.trim().is_empty() {
                bail!("pull[{i}].url must not be empty");
            }
            if !(src.url.starts_with("http://") || src.url.starts_with("https://")) {
                bail!("pull[{i}].url must be http(s)://");
            }
        }
        Ok(())
    }

    fn ttl_secs_opt(&self) -> Option<u64> {
        self.cache.ttl_secs
    }

    /// Resolve the HTTP listen address from config.
    pub fn dash_addr(&self) -> Result<SocketAddr> {
        format!("{}:{}", self.dash.listen, self.dash.port)
            .parse()
            .context("invalid dash.listen/port")
    }

    /// Cache directory path for a given channel id.
    pub fn channel_dir(&self, channel_id: &str) -> PathBuf {
        self.cache.dir.join("live").join(channel_id)
    }

    /// DASH egress is on (`dash` or `both`).
    pub fn is_dash(&self) -> bool {
        matches!(self.output_mode, OutputMode::Dash | OutputMode::Both)
    }

    /// MPEG-TS egress is on (`mpegts` or `both`).
    pub fn is_mpegts(&self) -> bool {
        matches!(self.output_mode, OutputMode::Mpegts | OutputMode::Both)
    }

    /// Cache root holding DASH media as `live/<channel>/`. Kept apart from the
    /// MPEG-TS files in `both`, because each side numbers and prunes `seg_*`.
    pub fn dash_cache_dir(&self) -> PathBuf {
        match self.output_mode {
            OutputMode::Both => self.cache.dir.join("dash"),
            _ => self.cache.dir.clone(),
        }
    }
}

/// Return true if `channel` is a safe path segment for cache and HTTP URLs.
pub fn is_safe_channel(channel: &str) -> bool {
    !channel.is_empty()
        && channel.len() <= 128
        && channel
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Default enable for API-created channels.
pub fn default_enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cache(window: usize, ttl: Option<u64>, max_retain: u64) -> CacheConfig {
        CacheConfig {
            dir: PathBuf::from("./cache"),
            segment_duration_secs: 2.0,
            window_segments: window,
            dash_window_segments: 60,
            ttl_secs: ttl,
            max_retain_secs: max_retain,
            cleanup_interval_secs: 30,
            reencode_profile: ReencodeProfile::Off,
        }
    }

    #[test]
    fn effective_ttl_capped_at_max_retain() {
        let c = sample_cache(150, Some(600), 300);
        assert_eq!(c.effective_ttl_secs(), 300);
    }

    #[test]
    fn effective_ttl_defaults_to_900_capped_by_max_retain() {
        let c = sample_cache(90, None, 900);
        assert_eq!(c.window_secs(), 180);
        assert_eq!(c.effective_ttl_secs(), 900);
        let capped = sample_cache(90, None, 300);
        assert_eq!(capped.effective_ttl_secs(), 300);
    }

    #[test]
    fn window_must_fit_max_retain() {
        let cfg = Config {
            dash: DashConfig {
                listen: "0.0.0.0".into(),
                port: 8080,
            },
            cache: sample_cache(200, None, 300), // 400s window > 300
            output_mode: OutputMode::Dash,
            mpegts: MpegTsConfig::default(),
            reconnect_secs: 3,
            recovery: RecoveryConfig::default(),
            source: SourceConfig::default(),
            pull: vec![],
            logging: fleet_logging::LoggingConfig::default(),
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn both_mode_enables_each_egress_and_separates_dash_files() {
        let cfg: Config = serde_yaml::from_str(
            "output_mode: both\ndash: {listen: 0.0.0.0, port: 1}\ncache: {dir: /c}\nsource: {enable: true}\n",
        )
        .unwrap();
        cfg.validate().unwrap();
        assert!(cfg.is_dash() && cfg.is_mpegts());
        assert_eq!(cfg.dash_cache_dir(), PathBuf::from("/c/dash"));
    }

    #[test]
    fn source_needs_dash_egress() {
        let cfg: Config = serde_yaml::from_str(
            "output_mode: mpegts\ndash: {listen: 0.0.0.0, port: 1}\ncache: {dir: /c}\nsource: {enable: true}\n",
        )
        .unwrap();
        assert!(cfg.validate().is_err());
    }
}
