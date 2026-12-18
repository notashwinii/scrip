//! `scripd`: owns this device's Scrip data, keeps it in sync with the other devices of its
//! mesh, and serves the `scrip` CLI over a private local socket.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use scrip_core::service::{Service, ServiceConfig, ipc};
use scrip_core::{CoreError, Result};

/// Run the Scrip background service for this device.
#[derive(Parser, Debug)]
#[command(name = "scripd", version)]
struct Args {
    /// Where this device's data lives [default: $XDG_DATA_HOME/scrip].
    #[arg(long, env = "SCRIP_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Socket the `scrip` CLI connects to [default: $XDG_RUNTIME_DIR/scrip.sock].
    #[arg(long, env = "SCRIP_SOCKET")]
    socket: Option<PathBuf>,
    /// This device's name as other devices see it [default: the host name].
    #[arg(long)]
    name: Option<String>,
    /// Local address to listen on for other devices.
    #[arg(long, default_value = "0.0.0.0:0")]
    bind: SocketAddr,
    /// Seconds between background syncs with the other devices and the mesh's spool.
    #[arg(long, default_value_t = 60)]
    sync_interval: u64,
    /// Direct connections only: no relays and no address lookup (local network and tests).
    #[arg(long)]
    offline: bool,
}

/// After a local change, wait this long for more changes before syncing.
const DEBOUNCE: Duration = Duration::from_secs(1);

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("scripd=info,warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    match run(Args::parse()).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("scripd: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<()> {
    let data_dir = args
        .data_dir
        .or_else(scrip_cli::default_data_dir)
        .ok_or_else(|| CoreError::Invalid("no data directory; pass --data-dir".into()))?;
    let socket = args
        .socket
        .or_else(scrip_cli::default_socket)
        .ok_or_else(|| CoreError::Invalid("no socket path; pass --socket".into()))?;
    let service = Arc::new(
        Service::start(ServiceConfig {
            data_dir: data_dir.clone(),
            device_name: args.name.unwrap_or_else(scrip_cli::host_name),
            offline: args.offline,
            bind: args.bind,
        })
        .await?,
    );
    let listener = ipc::bind(&socket)?;
    tracing::info!(
        data_dir = %data_dir.display(),
        socket = %socket.display(),
        "scripd ready"
    );

    let mut server = tokio::spawn(ipc::serve(service.clone(), listener));
    let mut syncer = tokio::spawn(sync_loop(
        service.clone(),
        Duration::from_secs(args.sync_interval.max(5)),
    ));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut clipboard = tokio::spawn(service.clone().clipboard_loop());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let mut clipboard = tokio::spawn(std::future::pending::<()>());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut incoming = tokio::spawn(service.clone().clipboard_incoming_loop());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let mut incoming = tokio::spawn(std::future::pending::<()>());
    // Either task ending means the daemon can no longer do its job: exit with an error so a
    // supervisor restarts it, rather than running on half-dead.
    let failed = tokio::select! {
        () = shutdown_signal() => None,
        _ = &mut server => Some("the CLI socket server stopped"),
        _ = &mut syncer => Some("the sync loop stopped"),
        _ = &mut clipboard => Some("the clipboard watcher stopped"),
        _ = &mut incoming => Some("the incoming clipboard writer stopped"),
    };
    tracing::info!("shutting down");
    server.abort();
    syncer.abort();
    clipboard.abort();
    incoming.abort();
    let _ = std::fs::remove_file(&socket);
    // Wait for in-flight requests to let go of the service, but not forever.
    for _ in 0..50 {
        if Arc::strong_count(&service) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if let Ok(service) = Arc::try_unwrap(service) {
        service.shutdown().await?;
    }
    match failed {
        Some(why) => Err(CoreError::Invalid(why.into())),
        None => Ok(()),
    }
}

/// Syncs with every device (and drains and pushes the mesh's spool) at start, on a timer, and
/// soon after each local change.
async fn sync_loop(service: Arc<Service>, interval: Duration) {
    let changed = service.changed();
    let mut first = true;
    loop {
        if !std::mem::take(&mut first) {
            tokio::select! {
                () = tokio::time::sleep(interval) => {}
                () = changed.notified() => tokio::time::sleep(DEBOUNCE).await,
            }
        }
        // Expired content and the bytes of burned or expired files go, paired or not.
        if let Err(e) = service.maintain().await {
            tracing::warn!(error = %e, "housekeeping failed");
        }
        if !service.is_paired().await.unwrap_or(false) {
            continue;
        }
        match service.sync_round().await {
            Ok((results, spool)) => {
                for outcome in &results {
                    tracing::debug!("{}", scrip_cli::sync_line(outcome));
                }
                if let Some(spool) = &spool {
                    match &spool.error {
                        Some(_) => tracing::warn!("{}", scrip_cli::spool_line(spool)),
                        None => tracing::debug!("{}", scrip_cli::spool_line(spool)),
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "background sync failed"),
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
