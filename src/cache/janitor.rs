use crate::cache::RetentionRegistry;
use crate::config::Config;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::{debug, info, warn};

/// Cap deletions per channel per sweep so one large directory cannot starve others.
/// Raised so a 5‑minute backlog (≈150 segs × media+dur) clears in one pass.
const MAX_DELETIONS_PER_CHANNEL_SWEEP: usize = 500;

/// Periodically delete stale **segment** files under `cache/live/`.
///
/// Age limit is [`Config::cache.max_retain_secs`] (default 300s). Segments older
/// than that are removed even when retention watermarks would protect them —
/// stuck clients must not pin disk forever.
///
/// Also removes leftover `cache/live.prev*` / `cache/live.bak*` trees whose
/// mtime exceeds the same TTL (manual renames / failed upgrades).
///
/// Preserves `init.mp4` while a live window still has segments. When every
/// `seg_*.m4s` has expired but `index.mpd` remains, the MPD (and orphan init)
/// are removed so HTTP does not keep serving a ghost timeline after ingest dies.
///
/// `dash_retention` covers the separate DASH tree written in `output_mode: both`.
pub async fn run(
    cfg: Arc<Config>,
    retention: Arc<RetentionRegistry>,
    dash_retention: Arc<RetentionRegistry>,
) {
    let interval = Duration::from_secs(cfg.cache.cleanup_interval_secs.max(1));
    let ttl = Duration::from_secs(cfg.cache.effective_ttl_secs());
    let cache_root = cfg.cache.dir.clone();
    let live_root = cache_root.join("live");
    let dash_root = cfg.dash_cache_dir();
    let dash_live = (dash_root != cache_root).then(|| dash_root.join("live"));

    info!(
        root = %live_root.display(),
        ttl_secs = ttl.as_secs(),
        max_retain_secs = cfg.cache.max_retain_secs,
        interval_secs = interval.as_secs(),
        max_deletions_per_channel_sweep = MAX_DELETIONS_PER_CHANNEL_SWEEP,
        "cache janitor started (hard max retain; age overrides retention; drops orphan mpd)"
    );

    loop {
        match tokio::task::spawn_blocking({
            let cache_root = cache_root.clone();
            let live_root = live_root.clone();
            let dash_live = dash_live.clone();
            let retention = Arc::clone(&retention);
            let dash_retention = Arc::clone(&dash_retention);
            move || {
                let mut removed = sweep_stale_cache_trees(&cache_root, ttl);
                removed += sweep(&live_root, ttl, &retention);
                if let Some(root) = &dash_live {
                    removed += sweep(root, ttl, &dash_retention);
                }
                removed
            }
        })
        .await
        {
            Ok(_) => {}
            Err(err) => warn!("cache janitor task join error: {err:#}"),
        }
        tokio::time::sleep(interval).await;
    }
}

/// Remove leftover renamed live trees (`live.prev*`, `live.bak*`) past TTL.
fn sweep_stale_cache_trees(cache_root: &Path, ttl: Duration) -> usize {
    if !cache_root.is_dir() {
        return 0;
    }
    let now = SystemTime::now();
    let Ok(entries) = fs::read_dir(cache_root) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_leftover = name.starts_with("live.prev")
            || name.starts_with("live.bak")
            || name == "live.prev"
            || name == "live.bak";
        if !is_leftover {
            continue;
        }
        if !dir_is_expired(&path, now, ttl) {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => {
                info!(dir = %path.display(), "deleted stale cache tree");
                removed += 1;
            }
            Err(err) => warn!(dir = %path.display(), %err, "failed to delete stale cache tree"),
        }
    }
    removed
}

/// Scan channel dirs under `live_root` and delete expired media segments (batched).
fn sweep(live_root: &Path, ttl: Duration, retention: &RetentionRegistry) -> usize {
    if !live_root.is_dir() {
        return 0;
    }

    let now = SystemTime::now();
    let mut removed = 0usize;

    let Ok(channels) = fs::read_dir(live_root) else {
        return 0;
    };

    for entry in channels.flatten() {
        let channel_dir = entry.path();
        if !channel_dir.is_dir() {
            continue;
        }
        let channel_id = entry.file_name().into_string().unwrap_or_default();
        removed += sweep_channel(
            &channel_id,
            &channel_dir,
            now,
            ttl,
            retention,
            MAX_DELETIONS_PER_CHANNEL_SWEEP,
        );
    }

    if removed > 0 {
        debug!(removed, "cache janitor cleaned old segment files");
    }
    removed
}

fn sweep_channel(
    channel_id: &str,
    channel_dir: &Path,
    now: SystemTime,
    ttl: Duration,
    retention: &RetentionRegistry,
    mut budget: usize,
) -> usize {
    if budget == 0 {
        return 0;
    }
    let Ok(entries) = fs::read_dir(channel_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    let mut segment_remaining = 0usize;
    let mut mpd_path: Option<PathBuf> = None;
    let mut init_path: Option<PathBuf> = None;
    let mut expired_segs: Vec<PathBuf> = Vec::new();
    let mut expired_tmps: Vec<PathBuf> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if name == "index.mpd" {
            mpd_path = Some(path);
            continue;
        }
        if name == "init.mp4" {
            init_path = Some(path);
            continue;
        }

        if name.ends_with(".tmp") {
            if file_is_expired(&path, now, Duration::from_secs(60)) {
                expired_tmps.push(path);
            }
            continue;
        }

        let is_segment = name.starts_with("seg_")
            && (name.ends_with(".m4s") || name.ends_with(".ts") || name.ends_with(".dur"));
        if !is_segment {
            continue;
        }

        // Hard age limit wins over retention — 5‑minute policy.
        if file_is_expired(&path, now, ttl) {
            expired_segs.push(path);
            continue;
        }

        let seg_num = parse_seg_number(name);
        let protected = seg_num.is_some_and(|n| !retention.may_delete_seg(channel_id, n));
        if protected {
            if name.ends_with(".m4s") || name.ends_with(".ts") {
                segment_remaining += 1;
            }
            continue;
        }

        // Within TTL but below retention floor: leave for sliding-window prune.
        if name.ends_with(".m4s") || name.ends_with(".ts") {
            segment_remaining += 1;
        }
    }

    for path in expired_tmps {
        if budget == 0 {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
            budget -= 1;
        }
    }

    let mut expired_left = expired_segs.len();
    for path in expired_segs {
        if budget == 0 {
            break;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                debug!(file = %path.display(), "deleted expired segment");
                removed += 1;
                budget -= 1;
                expired_left = expired_left.saturating_sub(1);
            }
            Err(err) => warn!(file = %path.display(), %err, "failed to delete segment"),
        }
    }

    if segment_remaining == 0 && expired_left == 0 {
        if let Some(mpd) = mpd_path {
            if file_is_expired(&mpd, now, ttl) && budget > 0 {
                match fs::remove_file(&mpd) {
                    Ok(()) => {
                        debug!(file = %mpd.display(), "deleted orphan index.mpd (no segments)");
                        removed += 1;
                        budget -= 1;
                        if let Some(init) = init_path {
                            if budget > 0 && fs::remove_file(&init).is_ok() {
                                debug!(file = %init.display(), "deleted orphan init.mp4");
                                removed += 1;
                            }
                        }
                    }
                    Err(err) => warn!(file = %mpd.display(), %err, "failed to delete orphan mpd"),
                }
            }
        }
    }

    removed
}

fn parse_seg_number(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("seg_")?;
    let num = rest
        .strip_suffix(".m4s")
        .or_else(|| rest.strip_suffix(".ts"))
        .or_else(|| rest.strip_suffix(".dur"))?;
    num.parse().ok()
}

/// Return true if the file's mtime is older than `ttl` relative to `now`.
fn file_is_expired(path: &Path, now: SystemTime, ttl: Duration) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    now.duration_since(modified)
        .map(|age| age > ttl)
        .unwrap_or(false)
}

fn dir_is_expired(path: &Path, now: SystemTime, ttl: Duration) -> bool {
    file_is_expired(path, now, ttl)
}

/// Best-effort delete of an entire channel cache directory (e.g. after stream ends).
pub fn remove_channel_dir(cache_dir: &Path, channel: &str) {
    let dir: PathBuf = cache_dir.join("live").join(channel);
    if dir.is_dir() {
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::RetentionRegistry;
    use std::time::SystemTime;

    #[test]
    fn age_deletes_even_when_retention_protects() {
        let dir = tempfile::tempdir().unwrap();
        let ch = dir.path().join("ch1");
        fs::create_dir_all(&ch).unwrap();
        let seg = ch.join("seg_1.ts");
        fs::write(&seg, b"x").unwrap();

        // Backdate mtime beyond TTL.
        let past = SystemTime::now() - Duration::from_secs(400);
        filetime::set_file_mtime(&seg, filetime::FileTime::from_system_time(past)).unwrap();

        let retention = RetentionRegistry::new(2);
        retention.register_mpegts_cursor("ch1", 1); // would protect seg_1

        let removed = sweep_channel(
            "ch1",
            &ch,
            SystemTime::now(),
            Duration::from_secs(300),
            &retention,
            500,
        );
        assert_eq!(removed, 1);
        assert!(!seg.exists());
    }
}
