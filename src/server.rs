use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use crate::config::{RuntimeSettings, VoiceoverMode};
use crate::dj_brain::DjBrain;
use crate::mixer::{MixerCommand, NowPlayingState, StreamEngine};
use crate::navidrome::NavidromeClient;
use crate::store::LibraryStore;
use crate::tts::{KokoroClient, VoicePreset, preset_custom_blends};

const INDEX_HTML: &str = include_str!("../static/index.html");

#[derive(Clone)]
pub struct AppState {
    pub navidrome: Arc<NavidromeClient>,
    pub store: Arc<LibraryStore>,
    pub brain: Arc<DjBrain>,
    pub tts: Arc<KokoroClient>,
    pub engine: Arc<StreamEngine>,
    pub mixer_tx: mpsc::Sender<MixerCommand>,
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_handler))
        .route("/stream.mp3", get(stream_mp3_handler))
        .route("/api/status", get(status_handler))
        .route("/api/voices", get(voices_handler))
        .route("/api/voiceover", post(voiceover_handler))
        .route("/api/dj/pivot", post(pivot_handler))
        .route("/api/player/skip", post(skip_handler))
        .route("/api/track/like", post(like_handler))
        .route("/api/track/dislike", post(dislike_handler))
        .route("/api/playlist/save", post(save_playlist_handler))
        .route("/api/library/sync", post(sync_library_handler))
        .route("/api/cover/{id}", get(cover_art_handler))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn stream_mp3_handler(State(state): State<AppState>) -> Response {
    let rx = state.engine.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|item| match item {
        Ok(bytes) => Some(Ok::<_, Infallible>(bytes)),
        Err(_) => None,
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header(header::CACHE_CONTROL, "no-store, no-cache")
        .header("icy-name", "Navidrome AI DJ")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Serialize)]
struct HealthStatus {
    navidrome: bool,
    llm: bool,
    kokoro: bool,
}

#[derive(Serialize)]
struct LibrarySummary {
    track_count: usize,
    last_synced_epoch: Option<u64>,
}

#[derive(Serialize)]
struct StatusResponse {
    health: HealthStatus,
    library: LibrarySummary,
    settings: RuntimeSettings,
    now_playing: NowPlayingState,
}

async fn status_handler(State(state): State<AppState>) -> Json<StatusResponse> {
    let (nav_ok, llm_ok, kokoro_ok, track_count, last_synced, settings, now_playing) = tokio::join!(
        async { state.navidrome.ping().await.is_ok() },
        state.brain.llm_healthy(),
        state.tts.healthy(),
        state.store.track_count(),
        state.store.last_synced_epoch(),
        state.store.settings(),
        state.engine.status(),
    );

    Json(StatusResponse {
        health: HealthStatus {
            navidrome: nav_ok,
            llm: llm_ok,
            kokoro: kokoro_ok,
        },
        library: LibrarySummary {
            track_count,
            last_synced_epoch: last_synced,
        },
        settings,
        now_playing,
    })
}

#[derive(Serialize)]
struct VoicesResponse {
    voices: Vec<String>,
    presets: Vec<VoicePreset>,
}

async fn voices_handler(State(state): State<AppState>) -> Json<VoicesResponse> {
    let voices = state.tts.list_voices().await;
    Json(VoicesResponse {
        voices,
        presets: preset_custom_blends(),
    })
}

#[derive(Deserialize)]
struct VoiceoverUpdate {
    voiceover_mode: Option<VoiceoverMode>,
    kokoro_voice: Option<String>,
    kokoro_speed: Option<f32>,
    crossfade_seconds: Option<f32>,
}

async fn voiceover_handler(
    State(state): State<AppState>,
    Json(req): Json<VoiceoverUpdate>,
) -> Result<Json<RuntimeSettings>, (StatusCode, String)> {
    let prev = state.store.settings().await;
    let updated = state
        .store
        .update_settings(|s| {
            if let Some(m) = req.voiceover_mode {
                s.voiceover_mode = m;
            }
            if let Some(ref v) = req.kokoro_voice {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    s.kokoro_voice = trimmed.to_string();
                }
            }
            if let Some(sp) = req.kokoro_speed {
                s.kokoro_speed = sp.clamp(0.5, 2.0);
            }
            if let Some(cf) = req.crossfade_seconds {
                s.crossfade_seconds = cf.clamp(0.0, 12.0);
            }
        })
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if prev.voiceover_mode != updated.voiceover_mode || prev.kokoro_voice != updated.kokoro_voice {
        let _ = state.mixer_tx.send(MixerCommand::RefreshQueue).await;
    }

    Ok(Json(updated))
}

#[derive(Deserialize)]
struct PivotRequest {
    prompt: Option<String>,
}

async fn pivot_handler(
    State(state): State<AppState>,
    Json(req): Json<PivotRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let clean = req
        .prompt
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    state
        .mixer_tx
        .send(MixerCommand::Pivot {
            prompt: clean.clone(),
        })
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "prompt": clean })))
}

async fn skip_handler(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .mixer_tx
        .send(MixerCommand::Skip)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn like_handler(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let np = state.engine.status().await;
    let Some(track) = np.track else {
        return Err((StatusCode::BAD_REQUEST, "No track currently playing".into()));
    };
    state
        .navidrome
        .set_starred(&track.id, true)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    let _ = state.store.set_track_starred(&track.id, true).await;
    Ok(Json(serde_json::json!({ "ok": true, "track_id": track.id })))
}

async fn dislike_handler(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let np = state.engine.status().await;
    let Some(track) = np.track else {
        return Err((StatusCode::BAD_REQUEST, "No track currently playing".into()));
    };
    let _ = state.store.record_dislike(&track).await;
    let _ = state.mixer_tx.send(MixerCommand::Skip).await;
    Ok(Json(serde_json::json!({ "ok": true, "track_id": track.id })))
}

#[derive(Serialize)]
struct SavePlaylistResponse {
    id: Option<String>,
    name: String,
    track_count: usize,
}

async fn save_playlist_handler(
    State(state): State<AppState>,
) -> Result<Json<SavePlaylistResponse>, (StatusCode, String)> {
    let np = state.engine.status().await;
    let mut ids = Vec::new();
    if let Some(t) = np.track {
        ids.push(t.id);
    }
    for t in np.upcoming {
        if !ids.contains(&t.id) {
            ids.push(t.id);
        }
    }
    if ids.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "No active set to save".into()));
    }
    let name = format!(
        "AI DJ - {}",
        np.block_title.unwrap_or_else(|| "Live Set".into())
    );
    let id = state
        .navidrome
        .create_playlist(&name, &ids)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(SavePlaylistResponse {
        id,
        name,
        track_count: ids.len(),
    }))
}

async fn sync_library_handler(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let tracks = state
        .navidrome
        .sync_all_songs()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    let count = state
        .store
        .replace_library(tracks)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "track_count": count })))
}

async fn cover_art_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    let bytes = state
        .navidrome
        .fetch_cover_art(&id)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;

    let content_type = if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else {
        "image/jpeg"
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(bytes))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::http_client::HttpClient;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn server_routes_toggle_voiceover_and_serve_ui() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::from_env();
        cfg.data_dir = dir.path().to_path_buf();

        let http = HttpClient::default();
        let store = Arc::new(
            LibraryStore::load(cfg.data_dir.clone(), cfg.initial_runtime_settings()).unwrap(),
        );
        let navidrome = Arc::new(NavidromeClient::from_config(&cfg, http.clone()));
        let brain = Arc::new(DjBrain::from_config(&cfg, http.clone(), store.clone()));
        let tts = Arc::new(KokoroClient::from_config(&cfg, http));
        let engine = StreamEngine::new(cfg, navidrome.clone(), store.clone(), brain.clone(), tts.clone());
        let mixer_tx = engine.command_sender();

        let state = AppState {
            navidrome,
            store: store.clone(),
            brain,
            tts,
            engine,
            mixer_tx,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let body = r#"{"voiceover_mode":"off","kokoro_voice":"am_michael+af_heart"}"#;
        let req = format!(
            "POST /api/voiceover HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains(r#""voiceover_mode":"off""#));
        assert!(resp.contains(r#""kokoro_voice":"am_michael+af_heart""#));

        let mut ui_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        ui_stream
            .write_all(format!("GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut ui_resp = String::new();
        ui_stream.read_to_string(&mut ui_resp).await.unwrap();
        assert!(ui_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(ui_resp.contains("Navidrome AI DJ"));

        server_task.abort();
    }
}
