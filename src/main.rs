use std::sync::Arc;

use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use memory_gateway::config::AppConfig;
use memory_gateway::r2::R2Client;
use memory_gateway::server::{build_router, AppState};
use memory_gateway::storage::MemoryStore;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = AppConfig::from_env()?;
    info!(?cfg, "starting memory-gateway");

    let r2 = R2Client::new(cfg.r2.clone())?;
    let store = MemoryStore::new(
        cfg.duckdb_bin.clone(),
        cfg.cache_db_path.clone(),
        cfg.query_timeout_ms,
        cfg.max_query_rows,
        r2,
    )
    .await?;

    match store.sync_from_r2().await {
        Ok(sync) => info!(
            discovered = sync.objects_discovered,
            ingested = sync.objects_ingested,
            "initial R2 sync complete"
        ),
        Err(err) => warn!(error = %err, "initial R2 sync failed; serving with empty/existing cache"),
    }

    let state = AppState {
        store,
        tokens: Arc::new(cfg.tokens),
    };
    let app = build_router(state, cfg.max_body_bytes);

    let listener = TcpListener::bind(&cfg.bind_addr).await?;
    info!(addr = %cfg.bind_addr, "memory-gateway listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    info!("shutdown signal received");
}
