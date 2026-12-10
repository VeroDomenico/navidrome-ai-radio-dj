mod config;
mod dj_brain;
mod http_client;
mod mixer;
mod navidrome;
mod server;
mod store;
mod tts;

use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::dj_brain::DjBrain;
use crate::http_client::HttpClient;
use crate::mixer::StreamEngine;
use crate::navidrome::NavidromeClient;
use crate::server::{AppState, build_router};
use crate::store::LibraryStore;
use crate::tts::KokoroClient;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = Config::from_env();
    let http = HttpClient::default();

    let store = Arc::new(LibraryStore::load(
        cfg.data_dir.clone(),
        cfg.initial_runtime_settings(),
    )?);
    let navidrome = Arc::new(NavidromeClient::from_config(&cfg, http.clone()));
    let brain = Arc::new(DjBrain::from_config(&cfg, http.clone(), store.clone()));
    let tts = Arc::new(KokoroClient::from_config(&cfg, http.clone()));
    let engine = StreamEngine::new(
        cfg.clone(),
        navidrome.clone(),
        store.clone(),
        brain.clone(),
        tts.clone(),
    );

    // Optionally register the live AI DJ stream in Navidrome's Internet Radio tab.
    if cfg.navidrome_register_radio {
        let nav_reg = navidrome.clone();
        let radio_name = cfg.navidrome_radio_name.clone();
        let stream_url = format!("{}/stream.mp3", cfg.public_base_url);
        let home_url = cfg.public_base_url.clone();
        tokio::spawn(async move {
            if let Err(err) = nav_reg
                .ensure_internet_radio(&radio_name, &stream_url, &home_url)
                .await
            {
                warn!("Could not register Navidrome Internet Radio station: {err}");
            } else {
                info!("Registered '{radio_name}' in Navidrome Internet Radio ({stream_url})");
            }
        });
    }

    // Background library sync loop (runs immediately on startup, then every SYNC_INTERVAL_SECONDS).
    {
        let nav_sync = navidrome.clone();
        let store_sync = store.clone();
        let interval = cfg.sync_interval_seconds;
        tokio::spawn(async move {
            loop {
                match nav_sync.sync_all_songs().await {
                    Ok(tracks) => {
                        match store_sync.replace_library(tracks).await {
                            Ok(count) => info!("Synced {count} tracks from Navidrome"),
                            Err(err) => warn!("Failed saving synced library: {err}"),
                        }
                    }
                    Err(err) => {
                        warn!("Navidrome sync skipped/failed (check NAVIDROME_URL/credentials): {err}");
                    }
                }
                tokio::time::sleep(Duration::from_secs(interval)).await;
            }
        });
    }

    // Start the headless audio streaming mixer loop.
    {
        let engine_run = engine.clone();
        tokio::spawn(async move {
            engine_run.run().await;
        });
    }

    let state = AppState {
        navidrome,
        store,
        brain,
        tts,
        engine: engine.clone(),
        mixer_tx: engine.command_sender(),
    };

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!("Navidrome AI DJ listening on http://{addr}");
    info!("Live audio stream available at {}/stream.mp3", cfg.public_base_url);

    axum::serve(listener, build_router(state)).await?;
    Ok(())
}
