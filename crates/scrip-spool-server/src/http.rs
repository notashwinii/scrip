//! Axum routes for the Blind Spool API (spec §5.3).
//!
//! | Method | Path                         | Signed method tag | Signed subject        |
//! |--------|------------------------------|-------------------|-----------------------|
//! | PUT    | `/v1/mailbox/{mailbox}`      | `Put`             | BLAKE3(body)          |
//! | GET    | `/v1/mailbox/{mailbox}`      | `List`            | 32 zero bytes         |
//! | GET    | `/v1/mailbox/{mailbox}/{id}` | `Get`             | envelope id           |
//! | DELETE | `/v1/mailbox/{mailbox}/{id}` | `Delete`          | envelope id           |
//!
//! PUT is ordered so that every check that needs no body passes before a single body byte is
//! read or an upload slot is taken: headers, ownership, freshness, the full signature over the
//! declared `x-scrip-body-hash`, first-contact proof of work, and a required `Content-Length`.
//! The body must then arrive within a deadline scaled to its declared length and match the
//! declared hash.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use scrip_proto::envelope::{is_well_formed, max_sealed_len};
use scrip_proto::spool_auth::{
    HEADER_PUBKEY, HEADER_SIGNATURE, HEADER_TIMESTAMP, RequestScope, SpoolAuth, SpoolMethod,
    verify_request,
};
use scrip_proto::{MailboxId, pow};
use serde::Serialize;
use tokio::sync::Semaphore;
use tower::limit::GlobalConcurrencyLimitLayer;
use tower_http::timeout::{RequestBodyDeadlineLayer, RequestBodyTimeoutLayer};

use crate::store::{EnvelopeMeta, Store, StoreError};

pub const HEADER_POW: &str = "x-scrip-pow";
pub const HEADER_TTL: &str = "x-scrip-ttl";
/// Hex BLAKE3 of the body, declared up front so the signature is verified before upload.
pub const HEADER_BODY_HASH: &str = "x-scrip-body-hash";
pub const MIN_TTL_SECS: u64 = 60;
pub const MAX_TTL_SECS: u64 = 48 * 60 * 60;

const MAX_CONCURRENT_REQUESTS: usize = 512;
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// In-flight uploads one mailbox may hold, so a single cheap PoW cannot pin every slot.
pub const MAX_UPLOADS_PER_MAILBOX: usize = 2;
/// Minimum sustained upload rate; slower bodies hit the size-scaled deadline.
const MIN_UPLOAD_BYTES_PER_SEC: u64 = 128 * 1024;
const UPLOAD_GRACE: Duration = Duration::from_secs(15);

/// Time allowed to receive a body of `len` bytes at the minimum rate.
pub fn upload_deadline(len: usize) -> Duration {
    UPLOAD_GRACE
        + Duration::from_secs(u64::try_from(len).unwrap_or(u64::MAX) / MIN_UPLOAD_BYTES_PER_SEC)
}

/// Per-mailbox in-flight upload counter.
#[derive(Clone, Default)]
pub struct UploadTracker(Arc<Mutex<HashMap<MailboxId, usize>>>);

pub struct UploadGuard {
    tracker: UploadTracker,
    mailbox: MailboxId,
}

impl UploadTracker {
    fn try_begin(&self, mailbox: MailboxId) -> Option<UploadGuard> {
        let mut map = self.0.lock().ok()?;
        let count = map.entry(mailbox).or_default();
        if *count >= MAX_UPLOADS_PER_MAILBOX {
            return None;
        }
        *count += 1;
        Some(UploadGuard {
            tracker: self.clone(),
            mailbox,
        })
    }
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.tracker.0.lock()
            && let Some(count) = map.get_mut(&self.mailbox)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.mailbox);
            }
        }
    }
}

/// Source of "now" so tests can exercise TTL and replay windows deterministically.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    })
}

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub pow_difficulty: u32,
    pub clock: Clock,
    /// Identity clients bind into every signature (spec §5.3), e.g. the public host name.
    pub audience: Arc<str>,
    /// Bounds memory held by in-flight upload bodies (each up to ~26 MiB).
    pub upload_slots: Arc<Semaphore>,
    pub uploads_per_mailbox: UploadTracker,
}

#[derive(Debug)]
pub enum ApiError {
    BadRequest(&'static str),
    Unauthorized,
    PowRequired(u32),
    TooLarge,
    LengthRequired,
    Timeout,
    Busy,
    Store(StoreError),
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pow_difficulty: Option<u32>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, error, pow_difficulty) = match self {
            Self::BadRequest(code) => (StatusCode::BAD_REQUEST, code, None),
            // One opaque code for every auth failure: don't tell probers which check failed.
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized", None),
            Self::PowRequired(bits) => (
                StatusCode::PRECONDITION_REQUIRED,
                "pow_required",
                Some(bits),
            ),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "too_large", None),
            Self::LengthRequired => (StatusCode::LENGTH_REQUIRED, "length_required", None),
            Self::Timeout => (StatusCode::REQUEST_TIMEOUT, "upload_too_slow", None),
            Self::Busy => (StatusCode::SERVICE_UNAVAILABLE, "busy", None),
            Self::Store(StoreError::MailboxFull) => {
                (StatusCode::INSUFFICIENT_STORAGE, "mailbox_full", None)
            }
            Self::Store(StoreError::DiskFull) => {
                (StatusCode::SERVICE_UNAVAILABLE, "spool_full", None)
            }
            Self::Store(StoreError::NotFound) => (StatusCode::NOT_FOUND, "not_found", None),
            Self::Store(StoreError::Io(e)) => {
                tracing::error!(error = %e, "spool storage failure");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal", None)
            }
        };
        (
            status,
            Json(ErrorBody {
                error,
                pow_difficulty,
            }),
        )
            .into_response()
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/mailbox/{mailbox}", get(list).put(put))
        .route("/v1/mailbox/{mailbox}/{id}", get(fetch).delete(remove))
        .layer(DefaultBodyLimit::max(max_sealed_len()))
        .layer(RequestBodyTimeoutLayer::new(BODY_IDLE_TIMEOUT))
        .layer(RequestBodyDeadlineLayer::new(BODY_DEADLINE))
        .layer(GlobalConcurrencyLimitLayer::new(MAX_CONCURRENT_REQUESTS))
        .with_state(state)
}

fn parse_mailbox(s: &str) -> Result<MailboxId, ApiError> {
    MailboxId::from_hex(s).map_err(|_| ApiError::BadRequest("bad_mailbox"))
}

fn parse_id(s: &str) -> Result<[u8; 32], ApiError> {
    let mut id = [0u8; 32];
    hex::decode_to_slice(s, &mut id).map_err(|_| ApiError::BadRequest("bad_envelope_id"))?;
    Ok(id)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Parses auth headers and runs the body-independent checks.
fn precheck(
    state: &AppState,
    headers: &HeaderMap,
    mailbox: &MailboxId,
) -> Result<SpoolAuth, ApiError> {
    let (Some(pk), Some(ts), Some(sig)) = (
        header_str(headers, HEADER_PUBKEY),
        header_str(headers, HEADER_TIMESTAMP),
        header_str(headers, HEADER_SIGNATURE),
    ) else {
        return Err(ApiError::Unauthorized);
    };
    let auth = SpoolAuth::from_headers(pk, ts, sig).map_err(|_| ApiError::Unauthorized)?;
    auth.precheck(mailbox, (state.clock)())
        .map_err(|_| ApiError::Unauthorized)?;
    Ok(auth)
}

fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    mailbox: &MailboxId,
    method: SpoolMethod,
    subject: [u8; 32],
) -> Result<(), ApiError> {
    let auth = precheck(state, headers, mailbox)?;
    let scope = RequestScope {
        audience: &state.audience,
        method,
        subject,
        ttl_secs: 0,
    };
    verify_request(&auth, &scope, mailbox, (state.clock)()).map_err(|_| ApiError::Unauthorized)
}

async fn put(
    State(state): State<AppState>,
    Path(mailbox): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<EnvelopeMeta>), ApiError> {
    let mailbox = parse_mailbox(&mailbox)?;
    let auth = precheck(&state, &headers, &mailbox)?;
    let ttl_secs = match header_str(&headers, HEADER_TTL) {
        None => 0,
        Some(v) => v
            .parse::<u64>()
            .map_err(|_| ApiError::BadRequest("bad_ttl"))?,
    };

    let mut body_hash = [0u8; 32];
    header_str(&headers, HEADER_BODY_HASH)
        .and_then(|v| hex::decode_to_slice(v, &mut body_hash).ok())
        .ok_or(ApiError::BadRequest("bad_body_hash"))?;
    let scope = RequestScope {
        audience: &state.audience,
        method: SpoolMethod::Put,
        subject: body_hash,
        ttl_secs,
    };
    verify_request(&auth, &scope, &mailbox, (state.clock)()).map_err(|_| ApiError::Unauthorized)?;

    if !state.store.mailbox_exists(&mailbox).await {
        let epoch = pow::epoch_of(auth.timestamp_secs);
        let solved = header_str(&headers, HEADER_POW)
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| pow::verify(&mailbox, epoch, n, state.pow_difficulty).is_ok());
        if !solved {
            return Err(ApiError::PowRequired(state.pow_difficulty));
        }
    }

    let declared = header_str(&headers, header::CONTENT_LENGTH.as_str())
        .and_then(|v| v.parse::<usize>().ok())
        .ok_or(ApiError::LengthRequired)?;
    if declared > max_sealed_len() {
        return Err(ApiError::TooLarge);
    }
    let _mailbox_slot = state
        .uploads_per_mailbox
        .try_begin(mailbox)
        .ok_or(ApiError::Busy)?;
    let _slot = state
        .upload_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::Busy)?;
    let bytes = tokio::time::timeout(
        upload_deadline(declared),
        axum::body::to_bytes(body, declared),
    )
    .await
    .map_err(|_| ApiError::Timeout)?
    .map_err(|_| ApiError::TooLarge)?;
    if blake3::hash(&bytes).as_bytes() != &body_hash {
        return Err(ApiError::BadRequest("body_hash_mismatch"));
    }
    if !is_well_formed(&bytes) {
        return Err(ApiError::BadRequest("bad_envelope"));
    }

    let now = (state.clock)();

    let ttl = if ttl_secs == 0 {
        MAX_TTL_SECS
    } else {
        ttl_secs.clamp(MIN_TTL_SECS, MAX_TTL_SECS)
    };
    let meta = state
        .store
        .put(mailbox, &bytes, now.saturating_add(ttl), now)
        .await?;
    Ok((StatusCode::CREATED, Json(meta)))
}

async fn list(
    State(state): State<AppState>,
    Path(mailbox): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Vec<EnvelopeMeta>>, ApiError> {
    let mailbox = parse_mailbox(&mailbox)?;
    authorize(&state, &headers, &mailbox, SpoolMethod::List, [0; 32])?;
    Ok(Json(state.store.list(&mailbox, (state.clock)()).await))
}

async fn fetch(
    State(state): State<AppState>,
    Path((mailbox, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Vec<u8>, ApiError> {
    let (mailbox, id) = (parse_mailbox(&mailbox)?, parse_id(&id)?);
    authorize(&state, &headers, &mailbox, SpoolMethod::Get, id)?;
    Ok(state.store.get(&mailbox, &id, (state.clock)()).await?)
}

async fn remove(
    State(state): State<AppState>,
    Path((mailbox, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let (mailbox, id) = (parse_mailbox(&mailbox)?, parse_id(&id)?);
    authorize(&state, &headers, &mailbox, SpoolMethod::Delete, id)?;
    state.store.delete(&mailbox, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_scales_with_declared_length() {
        assert_eq!(upload_deadline(0), UPLOAD_GRACE);
        assert_eq!(
            upload_deadline(128 * 1024 * 10),
            UPLOAD_GRACE + Duration::from_secs(10)
        );
        assert!(upload_deadline(max_sealed_len()) < BODY_DEADLINE);
    }

    #[test]
    fn per_mailbox_uploads_are_capped_and_released() {
        let tracker = UploadTracker::default();
        let a = MailboxId([1; 32]);
        let first = tracker.try_begin(a);
        let second = tracker.try_begin(a);
        assert!(first.is_some() && second.is_some());
        assert!(tracker.try_begin(a).is_none());
        assert!(tracker.try_begin(MailboxId([2; 32])).is_some());
        drop(first);
        assert!(tracker.try_begin(a).is_some());
    }
}
