//! Axum routes for the Blind Spool API (spec §5.3).
//!
//! | Method | Path                         | Signed method tag | Signed subject        |
//! |--------|------------------------------|-------------------|-----------------------|
//! | PUT    | `/v1/mailbox/{mailbox}`      | `Put`             | BLAKE3(body)          |
//! | GET    | `/v1/mailbox/{mailbox}`      | `List`            | 32 zero bytes         |
//! | GET    | `/v1/mailbox/{mailbox}/{id}` | `Get`             | envelope id           |
//! | DELETE | `/v1/mailbox/{mailbox}/{id}` | `Delete`          | envelope id           |
//!
//! PUT is ordered so that the cheap checks (headers, ownership, freshness, first-contact proof
//! of work, declared length, a free upload slot) all pass before a single body byte is read.

use std::sync::Arc;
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
pub const MIN_TTL_SECS: u64 = 60;
pub const MAX_TTL_SECS: u64 = 48 * 60 * 60;

const MAX_CONCURRENT_REQUESTS: usize = 512;
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_DEADLINE: Duration = Duration::from_secs(10 * 60);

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
}

#[derive(Debug)]
pub enum ApiError {
    BadRequest(&'static str),
    Unauthorized,
    PowRequired(u32),
    TooLarge,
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

    if !state.store.mailbox_exists(&mailbox).await {
        let epoch = pow::epoch_of(auth.timestamp_secs);
        let solved = header_str(&headers, HEADER_POW)
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| pow::verify(&mailbox, epoch, n, state.pow_difficulty).is_ok());
        if !solved {
            return Err(ApiError::PowRequired(state.pow_difficulty));
        }
    }

    let declared =
        header_str(&headers, header::CONTENT_LENGTH.as_str()).and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|len| len > max_sealed_len()) {
        return Err(ApiError::TooLarge);
    }
    let _slot = state
        .upload_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::Busy)?;
    let bytes = axum::body::to_bytes(body, max_sealed_len())
        .await
        .map_err(|_| ApiError::TooLarge)?;
    if !is_well_formed(&bytes) {
        return Err(ApiError::BadRequest("bad_envelope"));
    }

    let now = (state.clock)();
    let scope = RequestScope {
        audience: &state.audience,
        method: SpoolMethod::Put,
        subject: *blake3::hash(&bytes).as_bytes(),
        ttl_secs,
    };
    verify_request(&auth, &scope, &mailbox, now).map_err(|_| ApiError::Unauthorized)?;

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
