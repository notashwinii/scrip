use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use scrip_proto::pow::NEW_MAILBOX_DIFFICULTY;
use scrip_spool_server::{AppState, Store, StoreLimits, router, run_sweeper, system_clock};

const MIB: u64 = 1024 * 1024;

fn env_or<T: std::str::FromStr>(key: &str, default: T) -> Result<T, String> {
    match std::env::var(key) {
        Ok(v) => v
            .parse()
            .map_err(|_| format!("invalid value for {key}: {v}")),
        Err(_) => Ok(default),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let addr: SocketAddr = env_or("SCRIP_SPOOL_ADDR", SocketAddr::from(([127, 0, 0, 1], 8787)))?;
    let dir: PathBuf = env_or("SCRIP_SPOOL_DIR", PathBuf::from("./spool-data"))?;
    let limits = StoreLimits {
        max_mailbox_bytes: env_or("SCRIP_SPOOL_MAILBOX_MIB", 200)? * MIB,
        max_total_bytes: env_or("SCRIP_SPOOL_TOTAL_MIB", 10 * 1024)? * MIB,
    };
    let pow_difficulty = env_or("SCRIP_SPOOL_POW_BITS", NEW_MAILBOX_DIFFICULTY)?;

    let clock = system_clock();
    let store = Arc::new(Store::open(&dir, limits, clock()).await?);
    tokio::spawn(run_sweeper(
        store.clone(),
        clock.clone(),
        Duration::from_secs(60),
    ));

    let app = router(AppState {
        store,
        pow_difficulty,
        clock,
    });
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, dir = %dir.display(), "scrip-spool-server v{} listening", env!("CARGO_PKG_VERSION"));
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
