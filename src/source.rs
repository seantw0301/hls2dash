//! Embedded source_server: publishes the pulled channels to the P2P fleet
//! (HLS playlists, segments, edge register/push) from this same process.

use crate::config::Config;
use anyhow::{Context, Result};
use source_server::config::{load_config_with, ChannelConfig};
use source_server::{server, AppConfig, ChannelManager};
use std::sync::Arc;

/// Serves until the listener fails.
pub async fn run(cfg: Arc<Config>) -> Result<()> {
    let path = cfg.source.config.clone();
    let app = load(&cfg)?;
    let bind = app.server.bind_addr();
    // Fail before any worker starts, so a retry does not leave workers behind.
    drop(
        std::net::TcpListener::bind(&bind)
            .with_context(|| format!("source: cannot listen on {bind}"))?,
    );
    let admin_token = server::AdminToken::load(&path)?;
    let manager = ChannelManager::new(path, app.clone()).await?;
    manager.spawn_workers().await;
    tracing::info!(%bind, channels = app.channels.len(), "embedded source_server starting");
    server::run(bind, manager, app, admin_token).await
}

/// Reads the source_server file and points it at our DASH output on disk.
fn load(cfg: &Config) -> Result<AppConfig> {
    let share_dir = std::path::absolute(cfg.dash_cache_dir())?;
    let path = &cfg.source.config;
    load_config_with(path, |app| {
        app.origin_share.share_dir = Some(share_dir.to_string_lossy().into_owned());
        app.origin_share.download_segments = false;
        // The files are on this host already; 24 channels x 120 s would cost 1 GB of RAM.
        app.origin_share.memory_cache = false;
        merge_channels(cfg, app);
    })
    .with_context(|| format!("source: load {}", path.display()))
}

/// Channels follow `pull`; an entry in the source file only keeps its overrides.
fn merge_channels(cfg: &Config, app: &mut AppConfig) {
    let mut known = std::mem::take(&mut app.channels);
    for src in cfg.pull.iter().filter(|s| s.enable) {
        let dash_url = format!(
            "http://127.0.0.1:{}/live/{}/index.mpd",
            cfg.dash.port, src.channel
        );
        let channel = match known.iter().position(|c| c.id == src.channel) {
            Some(i) => ChannelConfig {
                dash_url,
                ..known.swap_remove(i)
            },
            None => ChannelConfig {
                id: src.channel.clone(),
                dash_url,
                enabled: true,
                cache_dir: None,
                cache_ttl_secs: None,
                publish_window_secs: None,
                mpd_poll_interval_secs: None,
                slice_indices: None,
            },
        };
        app.channels.push(channel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_follow_pull_and_keep_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.yaml");
        std::fs::write(
            &source,
            "server: {http_port: 7000, https_port: 7001}\n\
             channels:\n\
             - {id: b, dash_url: 'http://old/b', enabled: false}\n\
             - {id: gone, dash_url: 'http://old/gone'}\n",
        )
        .unwrap();
        let mut cfg: Config = serde_yaml::from_str(
            "output_mode: both\n\
             dash: {listen: 0.0.0.0, port: 51888}\n\
             cache: {dir: /c}\n\
             pull:\n\
             - {url: 'http://o/1', channel: a}\n\
             - {url: 'http://o/2', channel: b}\n\
             - {url: 'http://o/3', channel: off, enable: false}\n",
        )
        .unwrap();
        cfg.source.config = source;

        let app = load(&cfg).unwrap();
        let got: Vec<_> = app
            .channels
            .iter()
            .map(|c| (c.id.as_str(), c.enabled, c.dash_url.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("a", true, "http://127.0.0.1:51888/live/a/index.mpd"),
                ("b", false, "http://127.0.0.1:51888/live/b/index.mpd"),
            ]
        );
        assert_eq!(app.origin_share.share_dir.as_deref(), Some("/c/dash"));
        assert!(!app.origin_share.download_segments);
    }
}
