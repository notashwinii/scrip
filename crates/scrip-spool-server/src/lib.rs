//! Stateless zero-knowledge 48h Blind Spool: stores opaque, bucket-padded envelopes under
//! self-certifying mailbox ids and forgets them on expiry.

pub mod http;
pub mod store;

use std::sync::Arc;
use std::time::Duration;

pub use http::{AppState, Clock, router, system_clock};
pub use store::{Store, StoreLimits};

/// Removes expired envelopes forever; spawn once per server.
pub async fn run_sweeper(store: Arc<Store>, clock: Clock, every: Duration) {
    let mut tick = tokio::time::interval(every);
    loop {
        tick.tick().await;
        match store.sweep_expired(clock()).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(removed = n, "swept expired envelopes"),
            Err(e) => tracing::error!(error = %e, "sweep failed"),
        }
    }
}
