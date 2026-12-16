use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use scrip_proto::pow::{MAX_CLIENT_DIFFICULTY, NEW_MAILBOX_DIFFICULTY};
use scrip_spool_server::http::{UPLOAD_GRACE, UploadTracker};
use scrip_spool_server::{
    AppState, CorsOrigins, Store, StoreLimits, router_with_cors, run_sweeper, system_clock,
};
use tokio::sync::Semaphore;

const MIB: u64 = 1024 * 1024;

fn env_or<T: std::str::FromStr>(key: &str, default: T) -> Result<T, String> {
    match std::env::var(key) {
        Ok(v) => v
            .parse()
            .map_err(|_| format!("invalid value for {key}: {v}")),
        Err(_) => Ok(default),
    }
}

fn mib(key: &str, default: u64) -> Result<u64, String> {
    env_or(key, default)?
        .checked_mul(MIB)
        .ok_or_else(|| format!("{key} is too large"))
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
    // The audience is bound into every client signature; a shared default would let requests
    // signed for one spool be replayed at another, so it must be set explicitly.
    let audience = std::env::var("SCRIP_SPOOL_AUDIENCE")
        .map_err(|_| "SCRIP_SPOOL_AUDIENCE must be set to this spool's public host name")?;
    if audience.is_empty()
        || audience.len() > 255
        || audience
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(
            "SCRIP_SPOOL_AUDIENCE must be 1-255 printable characters without spaces".into(),
        );
    }
    let limits = StoreLimits {
        max_mailbox_bytes: mib("SCRIP_SPOOL_MAILBOX_MIB", 200)?,
        max_mailbox_entries: env_or("SCRIP_SPOOL_MAILBOX_ENTRIES", 1000)?,
        max_total_bytes: mib("SCRIP_SPOOL_TOTAL_MIB", 10 * 1024)?,
        max_total_entries: env_or("SCRIP_SPOOL_TOTAL_ENTRIES", 200_000)?,
    };
    let pow_difficulty = env_or("SCRIP_SPOOL_POW_BITS", NEW_MAILBOX_DIFFICULTY)?;
    if !(1..=MAX_CLIENT_DIFFICULTY).contains(&pow_difficulty) {
        return Err(
            format!("SCRIP_SPOOL_POW_BITS must be within 1..={MAX_CLIENT_DIFFICULTY}").into(),
        );
    }
    // Browser origins allowed to call the API (guest rooms): empty disables CORS, `*` allows any.
    let cors = CorsOrigins::parse(&std::env::var("SCRIP_SPOOL_CORS_ORIGINS").unwrap_or_default())?;
    if cors.is_any() {
        tracing::warn!(
            "SCRIP_SPOOL_CORS_ORIGINS is '*': any web page a visitor opens can call this spool; \
             list the guest page's exact origin instead"
        );
    }
    let upload_slots: usize = env_or("SCRIP_SPOOL_UPLOAD_SLOTS", 32)?;
    let download_slots: usize = env_or("SCRIP_SPOOL_DOWNLOAD_SLOTS", 256)?;
    if upload_slots == 0
        || download_slots == 0
        || limits.max_mailbox_entries == 0
        || limits.max_total_entries == 0
    {
        return Err("slot and entry limits must be at least 1".into());
    }

    let clock = system_clock();
    let store = Arc::new(Store::open(&dir, limits, clock()).await?);
    tokio::spawn(run_sweeper(
        store.clone(),
        clock.clone(),
        Duration::from_secs(60),
    ));

    let app = router_with_cors(
        AppState {
            store,
            pow_difficulty,
            clock,
            audience: audience.clone().into(),
            upload_slots: Arc::new(Semaphore::new(upload_slots)),
            uploads_per_mailbox: UploadTracker::default(),
            download_slots: Arc::new(Semaphore::new(download_slots)),
            downloads_per_mailbox: UploadTracker::default(),
            upload_grace: UPLOAD_GRACE,
        },
        &cors,
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, %audience, ?cors, dir = %dir.display(), "scrip-spool-server v{} listening", env!("CARGO_PKG_VERSION"));
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
