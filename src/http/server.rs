//! HTTP egress (DASH and/or MPEG-TS) + channel control APIs.

use super::channel_api;
use crate::channel::ChannelRegistry;
use crate::cache::RetentionRegistry;
use crate::config::Config;
use crate::mpegts::proto::{
    is_negotiated, parse_resume, GEN_RESPONSE_HEADER, PROTO_REQUEST_HEADER, PROTO_RESPONSE_HEADER,
    RESUME_HEADER,
};
use crate::mpegts::{
    channel_mpegts_buffered, mpegts_channel_gen, spawn_mpegts_stream, MpegTsStreamOpts,
};
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::io::ReaderStream;
use tower_http::cors::{Any, CorsLayer};
use tracing::info;

#[derive(Clone)]
pub struct AppState {
    pub cache_dir: PathBuf,
    /// Root of DASH media; differs from `cache_dir` only in `both`.
    pub dash_dir: PathBuf,
    pub registry: ChannelRegistry,
    pub cfg: Arc<Config>,
    pub retention: Arc<RetentionRegistry>,
    pub dash_retention: Arc<RetentionRegistry>,
}

impl FromRef<AppState> for ChannelRegistry {
    fn from_ref(state: &AppState) -> Self {
        state.registry.clone()
    }
}

#[derive(Serialize)]
struct ChannelsResponse {
    channels: Vec<ChannelInfo>,
}

#[derive(Serialize)]
struct ChannelInfo {
    id: String,
    /// Required when `output_mode: dash` (Origin CMAF / source_server / P2P path).
    #[serde(skip_serializing_if = "Option::is_none")]
    mpd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mpegts: Option<String>,
}

/// Serve live egress + channel APIs over HTTP.
pub async fn run(
    cfg: Arc<Config>,
    registry: ChannelRegistry,
    retention: Arc<RetentionRegistry>,
    dash_retention: Arc<RetentionRegistry>,
) -> anyhow::Result<()> {
    let addr = cfg.dash_addr()?;
    let live_root = cfg.cache.dir.join("live");
    std::fs::create_dir_all(&live_root)?;

    let state = AppState {
        cache_dir: cfg.cache.dir.clone(),
        dash_dir: cfg.dash_cache_dir(),
        registry,
        cfg: Arc::clone(&cfg),
        retention,
        dash_retention,
    };

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let mut app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/channels", get(list_channels_compat))
        .route("/metrics", get(metrics))
        .route(
            "/api/channels",
            get(channel_api::list_channels).post(channel_api::add_channel),
        )
        .route(
            "/api/channels/{channel_id}",
            put(channel_api::update_channel).delete(channel_api::remove_channel),
        )
        .route(
            "/api/channels/{channel_id}/enable",
            post(channel_api::enable_channel),
        )
        .route(
            "/api/channels/{channel_id}/disable",
            post(channel_api::disable_channel),
        )
        .route(
            "/api/channels/enable-all",
            post(channel_api::enable_all_channels),
        )
        .route(
            "/api/channels/disable-all",
            post(channel_api::disable_all_channels),
        );

    // Static segments win over `{file}`, so both sets can be registered together.
    if cfg.is_mpegts() {
        app = app.route("/live/{channel}/mpegts", get(serve_mpegts_stream));
        info!("HTTP egress: http://{addr}/live/<channel>/mpegts");
    }
    if cfg.is_dash() {
        app = app
            .route("/live/{channel}/index.mpd", get(serve_mpd))
            .route("/live/{channel}/{file}", get(serve_media));
        info!("HTTP egress: http://{addr}/live/<channel>/index.mpd");
    }

    let app = app.layer(cors).with_state(state);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    let channels = state.registry.active_count().await;
    let mode = state.cfg.output_mode.as_str();
    let body = format!(
        "hls2dash_active_channels {channels}\nhls2dash_output_mode{{mode=\"{mode}\"}} 1\n{}",
        crate::dash::render_origin_metrics("hls2dash")
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        body,
    )
}

async fn list_channels_compat(State(state): State<AppState>) -> Json<ChannelsResponse> {
    let channels = state
        .registry
        .list_active_discovery()
        .await
        .into_iter()
        .map(|(id, _)| ChannelInfo {
            mpd: state.cfg.is_dash().then(|| format!("/live/{id}/index.mpd")),
            mpegts: state.cfg.is_mpegts().then(|| format!("/live/{id}/mpegts")),
            id,
        })
        .collect();
    Json(ChannelsResponse { channels })
}

async fn serve_mpd(State(state): State<AppState>, Path(channel): Path<String>) -> Response {
    if !crate::config::is_safe_channel(&channel) {
        return (StatusCode::BAD_REQUEST, "invalid channel id").into_response();
    }
    let path = state
        .dash_dir
        .join("live")
        .join(&channel)
        .join("index.mpd");
    serve_file_stream(
        &path,
        "application/dash+xml",
        "no-cache, no-store, must-revalidate",
        Some("channel offline or mpd missing"),
    )
    .await
}

async fn serve_media(
    State(state): State<AppState>,
    Path((channel, file)): Path<(String, String)>,
) -> Response {
    if !crate::config::is_safe_channel(&channel) || !is_safe_file(&file) {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    }
    if let Some(seg_num) = parse_served_seg_number(&file) {
        state.dash_retention.touch_seg(&channel, seg_num);
    }
    let path = state.dash_dir.join("live").join(&channel).join(&file);
    let content_type = if file.ends_with(".mp4") || file.ends_with(".m4s") {
        "video/mp4"
    } else {
        "application/octet-stream"
    };
    serve_file_stream(&path, content_type, "no-cache", None).await
}

/// Continuous MPEG-TS (Flussonic / trans_server aligned): `GET /live/{channel}/mpegts`.
async fn serve_mpegts_stream(
    State(state): State<AppState>,
    Path(channel): Path<String>,
    req_headers: HeaderMap,
) -> Response {
    if !crate::config::is_safe_channel(&channel) {
        return (StatusCode::BAD_REQUEST, "invalid channel id").into_response();
    }
    if !state.cfg.is_mpegts() {
        return (StatusCode::NOT_FOUND, "mpegts mode disabled").into_response();
    }

    let channel_dir = state.cache_dir.join("live").join(&channel);
    let m = &state.cfg.mpegts;
    let negotiated = is_negotiated(
        req_headers
            .get(PROTO_REQUEST_HEADER)
            .and_then(|v| v.to_str().ok()),
    );
    let min_buffer = if negotiated {
        m.proto_min_buffer_segments
    } else {
        m.min_buffer_segments
    };
    let need = min_buffer.max(1);
    let have = channel_mpegts_buffered(&channel_dir);
    if have < need {
        let retry = retry_after_secs(need - have, state.cfg.cache.segment_duration_secs);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [
                (header::RETRY_AFTER, retry.to_string()),
                (header::HeaderName::from_static("x-buffer"), format!("{have}/{need}")),
            ],
            "mpegts stream not ready (waiting for buffer)",
        )
            .into_response();
    }
    let proto = negotiated.then(|| {
        req_headers
            .get(RESUME_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_resume)
    });
    let gen = negotiated.then(|| mpegts_channel_gen(&channel, &channel_dir));

    let mut rx = spawn_mpegts_stream(
        channel.clone(),
        channel_dir,
        MpegTsStreamOpts {
            poll_interval_secs: m.poll_interval_secs,
            holdback_segments: m.live_holdback_segments,
            min_buffer_segments: min_buffer,
            max_segment_lag: m.max_segment_lag,
            send_queue: m.send_queue,
            pace_egress: m.pace_egress,
            egress_chunk_ms: m.egress_chunk_ms,
            default_segment_duration_secs: state.cfg.cache.segment_duration_secs,
            proto,
        },
        Arc::clone(&state.retention),
    );

    let stream = async_stream::stream! {
        while let Some(item) = rx.recv().await {
            yield item;
        }
    };
    let body = Body::from_stream(stream);

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "video/mp2t".parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    headers.insert(header::CONNECTION, "keep-alive".parse().unwrap());
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        "*".parse().unwrap(),
    );
    if let Some(gen) = gen {
        headers.insert(PROTO_RESPONSE_HEADER, "1".parse().unwrap());
        headers.insert(GEN_RESPONSE_HEADER, gen.to_string().parse().unwrap());
    }

    (StatusCode::OK, headers, body).into_response()
}

/// `Retry-After` seconds for a 503: missing segments × segment length, 1–30.
fn retry_after_secs(missing: u64, seg_dur_secs: f64) -> u64 {
    let dur = if seg_dur_secs.is_finite() && seg_dur_secs > 0.0 {
        seg_dur_secs
    } else {
        2.0
    };
    ((missing as f64 * dur).ceil() as u64).clamp(1, 30)
}

async fn serve_file_stream(
    path: &std::path::Path,
    content_type: &str,
    cache_control: &str,
    not_found_body: Option<&'static str>,
) -> Response {
    match tokio::fs::File::open(path).await {
        Ok(file) => {
            let stream = ReaderStream::new(file);
            let body = Body::from_stream(stream);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CACHE_CONTROL, cache_control)
                .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => match not_found_body {
            Some(msg) => (StatusCode::NOT_FOUND, msg).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
    }
}

fn is_safe_file(file: &str) -> bool {
    !file.is_empty()
        && !file.contains("..")
        && !file.contains('/')
        && !file.contains('\\')
        && (file == "init.mp4"
            || file.ends_with(".m4s")
            || file.ends_with(".mp4")
            || file.ends_with(".mpd"))
}

fn parse_served_seg_number(file: &str) -> Option<u64> {
    let rest = file.strip_prefix("seg_")?;
    let num = rest
        .strip_suffix(".m4s")
        .or_else(|| rest.strip_suffix(".ts"))?;
    num.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::retry_after_secs;

    #[test]
    fn retry_after_is_clamped() {
        assert_eq!(retry_after_secs(1, 2.0), 2);
        assert_eq!(retry_after_secs(0, 2.0), 1);
        assert_eq!(retry_after_secs(100, 6.0), 30);
        assert_eq!(retry_after_secs(1, f64::NAN), 2);
    }
}
