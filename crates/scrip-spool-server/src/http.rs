//! Axum routes for the Blind Spool API (spec §5.3).
//!
//! | Method | Path                         | Signed subject        |
//! |--------|------------------------------|-----------------------|
//! | PUT    | `/v1/mailbox/{mailbox}`      | BLAKE3(body)          |
//! | GET    | `/v1/mailbox/{mailbox}`      | 32 zero bytes (list)  |
//! | GET    | `/v1/mailbox/{mailbox}/{id}` | envelope id           |
//! | DELETE | `/v1/mailbox/{mailbox}/{id}` | envelope id           |

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use scrip_proto::envelope::{MAX_ENVELOPE_PAYLOAD, sealed_len};
use scrip_proto::spool_auth::{
    HEADER_PUBKEY, HEADER_SIGNATURE, HEADER_TIMESTAMP, SpoolAuth, SpoolMethod, verify_request,
};
use scrip_proto::{MailboxId, pow};
use serde::Serialize;

use crate::store::{EnvelopeMeta, Store, StoreError};

pub const HEADER_POW: &str = "x-scrip-pow";
pub const HEADER_TTL: &str = "x-scrip-ttl";
pub const MIN_TTL_SECS: u64 = 60;
pub const MAX_TTL_SECS: u64 = 48 * 60 * 60;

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
}

#[derive(Debug)]
pub enum ApiError {
    BadRequest(&'static str),
    Unauthorized,
    PowRequired(u32),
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
            Self::Store(StoreError::MailboxFull(_)) => {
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
        .layer(DefaultBodyLimit::max(sealed_len(MAX_ENVELOPE_PAYLOAD)))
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

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    method: SpoolMethod,
    mailbox: &MailboxId,
    subject: &[u8; 32],
) -> Result<(), ApiError> {
    let (Some(pk), Some(ts), Some(sig)) = (
        header(headers, HEADER_PUBKEY),
        header(headers, HEADER_TIMESTAMP),
        header(headers, HEADER_SIGNATURE),
    ) else {
        return Err(ApiError::Unauthorized);
    };
    let auth = SpoolAuth::from_headers(pk, ts, sig).map_err(|_| ApiError::Unauthorized)?;
    verify_request(&auth, method, mailbox, subject, (state.clock)())
        .map_err(|_| ApiError::Unauthorized)
}

async fn put(
    State(state): State<AppState>,
    Path(mailbox): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<EnvelopeMeta>), ApiError> {
    let mailbox = parse_mailbox(&mailbox)?;
    if body.is_empty() {
        return Err(ApiError::BadRequest("empty_body"));
    }
    authorize(
        &state,
        &headers,
        SpoolMethod::Put,
        &mailbox,
        blake3::hash(&body).as_bytes(),
    )?;

    if !state.store.mailbox_exists(&mailbox).await {
        let nonce = header(&headers, HEADER_POW).and_then(|v| v.parse::<u64>().ok());
        let solved = nonce.is_some_and(|n| pow::verify(&mailbox, n, state.pow_difficulty).is_ok());
        if !solved {
            return Err(ApiError::PowRequired(state.pow_difficulty));
        }
    }

    let ttl = match header(&headers, HEADER_TTL) {
        None => MAX_TTL_SECS,
        Some(v) => v
            .parse::<u64>()
            .map_err(|_| ApiError::BadRequest("bad_ttl"))?,
    };
    let expires_at = (state.clock)() + ttl.clamp(MIN_TTL_SECS, MAX_TTL_SECS);
    let meta = state.store.put(mailbox, &body, expires_at).await?;
    Ok((StatusCode::CREATED, Json(meta)))
}

async fn list(
    State(state): State<AppState>,
    Path(mailbox): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Vec<EnvelopeMeta>>, ApiError> {
    let mailbox = parse_mailbox(&mailbox)?;
    authorize(&state, &headers, SpoolMethod::List, &mailbox, &[0; 32])?;
    Ok(Json(state.store.list(&mailbox, (state.clock)()).await))
}

async fn fetch(
    State(state): State<AppState>,
    Path((mailbox, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Vec<u8>, ApiError> {
    let (mailbox, id) = (parse_mailbox(&mailbox)?, parse_id(&id)?);
    authorize(&state, &headers, SpoolMethod::Get, &mailbox, &id)?;
    Ok(state.store.get(&mailbox, &id, (state.clock)()).await?)
}

async fn remove(
    State(state): State<AppState>,
    Path((mailbox, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let (mailbox, id) = (parse_mailbox(&mailbox)?, parse_id(&id)?);
    authorize(&state, &headers, SpoolMethod::Delete, &mailbox, &id)?;
    state.store.delete(&mailbox, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
