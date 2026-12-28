mod cache;
mod channel;
mod config;
mod dash;
mod demux;
mod hls;
mod http;
mod mpegts;
mod source;

use crate::channel::ChannelRegistry;
use crate::config::{Config, OutputMode};
use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

/// The malloc zig links for musl never returns freed blocks under 32 KB to the OS; demo1 sat at
/// 2.1 GB with 30 channels while about 10 MB per channel was in use. mimalloc v2 gives it back.
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, Parser)]
#[command(
    name = "hls2dash",
    about = "HLS pull → live MPEG-DASH or continuous MPEG-TS (H.264 + AAC)"
)]
struct Cli {
    /// Path to YAML config file
    #[arg(short, long, default_value = "config.yaml")]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config).with_context(|| {
        format!(
            "load config from {} (cwd={})",
            cli.config.display(),
            std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "?".into())
        )
    })?;
    // stdout + daily rolling files, pruned after `logging.retain_days` (default 3).
    let _log_guards = fleet_logging::init(
        "hls2dash",
        std::path::Path::new(&cfg.logging.dir),
        cfg.logging.retain_days,
        "info",
    )?;
    let cfg = Arc::new(cfg);

    std::fs::create_dir_all(&cfg.cache.dir)
        .with_context(|| format!("create cache dir {}", cfg.cache.dir.display()))?;

    let play = match cfg.output_mode {
        OutputMode::Dash => format!(
            "http://{}:{}/live/<channel>/index.mpd",
            cfg.dash.listen, cfg.dash.port
        ),
        OutputMode::Mpegts => format!(
            "http://{}:{}/live/<channel>/mpegts",
            cfg.dash.listen, cfg.dash.port
        ),
        OutputMode::Both => format!(
            "http://{}:{}/live/<channel>/{{index.mpd,mpegts}}",
            cfg.dash.listen, cfg.dash.port
        ),
    };

    info!(
        output_mode = cfg.output_mode.as_str(),
        play = %play,
        pull_sources = cfg.pull.len(),
        cache = %cfg.cache.dir.display(),
        segment_duration_secs = cfg.cache.segment_duration_secs,
        "hls2dash starting"
    );

    let retention = Arc::new(cache::RetentionRegistry::new(
        cfg.recovery.retention_grace_segments,
    ));

    // In `both`, DASH segments are numbered apart from MPEG-TS ones and need
    // their own watermarks; the single modes keep sharing one registry.
    let dash_retention = if cfg.output_mode == OutputMode::Both {
        Arc::new(cache::RetentionRegistry::new(
            cfg.recovery.retention_grace_segments,
        ))
    } else {
        Arc::clone(&retention)
    };

    let registry = ChannelRegistry::new(&cfg, Arc::clone(&retention), Arc::clone(&dash_retention));
    registry.seed_from_config(&cfg.pull).await?;

    let http_cfg = Arc::clone(&cfg);
    let janitor_cfg = Arc::clone(&cfg);
    let janitor_retention = Arc::clone(&retention);
    let http_registry = registry.clone();
    let http_retention = Arc::clone(&retention);
    let http_dash_retention = Arc::clone(&dash_retention);

    let http_task = tokio::spawn(supervise("http", move || {
        let cfg = Arc::clone(&http_cfg);
        let registry = http_registry.clone();
        let retention = Arc::clone(&http_retention);
        let dash_retention = Arc::clone(&http_dash_retention);
        async move { http::run(cfg, registry, retention, dash_retention).await }
    }));

    let janitor_task = tokio::spawn(supervise("cache-janitor", move || {
        let cfg = Arc::clone(&janitor_cfg);
        let retention = Arc::clone(&janitor_retention);
        let dash_retention = Arc::clone(&dash_retention);
        async move {
            cache::run(cfg, retention, dash_retention).await;
            Ok(())
        }
    }));

    if cfg.source.enable {
        let source_cfg = Arc::clone(&cfg);
        // Not in the select below: a source failure must not stop the egress.
        tokio::spawn(supervise("source", move || {
            let cfg = Arc::clone(&source_cfg);
            async move { source::run(cfg).await }
        }));
    }

    tokio::select! {
        _ = http_task => warn!("http supervisor ended"),
        _ = janitor_task => warn!("janitor supervisor ended"),
        _ = tokio::signal::ctrl_c() => {
            info!("shutdown signal received");
            let _ = registry.disable_all().await;
        }
    }

    Ok(())
}

async fn supervise<F, Fut>(name: &'static str, mut factory: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let mut backoff = Duration::from_secs(1);
    loop {
        info!(service = name, "service starting");
        match factory().await {
            Ok(()) => {
                warn!(service = name, "service returned Ok (unexpected); restarting");
                backoff = Duration::from_secs(1);
            }
            Err(err) => {
                error!(service = name, "service error: {err:#}; restarting");
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
        tokio::time::sleep(backoff).await;
    }
}
