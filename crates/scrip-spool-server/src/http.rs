//! Axum routes for the Blind Spool API.
//!
//! | Method | Path                         | Signed method tag | Signed subject        |
//! |--------|------------------------------|-------------------|-----------------------|
//! | PUT    | `/v1/mailbox/{mailbox}`      | `Put`             | BLAKE3(body)          |
//! | GET    | `/v1/mailbox/{mailbox}`      | `List`            | 32 zero bytes         |
//! | GET    | `/v1/mailbox/{mailbox}/{id}` | `Get`             | envelope id           |
//! | DELETE | `/v1/mailbox/{mailbox}/{id}` | `Delete`          | envelope id           |
//!
//! PUT checks everything that needs no body first: header syntax and the declared length and
//! envelope shape, then (with one opaque `401` for any failure) mailbox ownership, freshness and
//! the full signature over the declared `x-scrip-body-hash`, then first-contact proof of work
//! (harder as the spool fills), then per-mailbox and global upload slots. The body must then keep
//! up a minimum transfer rate, match the declared hash, and is committed by a task that a client
//! disconnect cannot cancel. Downloads are streamed from disk, never buffered whole.
//!
//! **Browsers.** Guest rooms run in a web page on another origin, so [`router_with_cors`] can
//! answer CORS for a configured list of origins (or any origin). CORS grants nothing a non-browser
//! client could not already do: every request is authenticated by its own signature, never by
//! cookies or ambient credentials (credentials are never allowed). Preflights are answered before
//! the concurrency limit and without touching the store.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::StreamExt;
use scrip_proto::envelope::{is_well_formed, is_well_formed_len, max_sealed_len};
use scrip_proto::pow::MAX_CLIENT_DIFFICULTY;
use scrip_proto::spool_auth::{
    HEADER_PUBKEY, HEADER_SIGNATURE, HEADER_TIMESTAMP, RequestScope, SpoolAuth, SpoolMethod,
    verify_request,
};
use scrip_proto::{MailboxId, pow};
use serde::Serialize;
use tokio::sync::Semaphore;
use tower::limit::GlobalConcurrencyLimitLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::timeout::RequestBodyDeadlineLayer;

use crate::store::{EnvelopeMeta, Store, StoreError};

pub use scrip_proto::spool_auth::{HEADER_BODY_HASH, HEADER_POW, HEADER_TTL};
pub const MIN_TTL_SECS: u64 = 60;
pub const MAX_TTL_SECS: u64 = 48 * 60 * 60;

const MAX_CONCURRENT_REQUESTS: usize = 512;
/// Backstop on any single request body, whatever the progress rule allows.
const BODY_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// In-flight uploads one mailbox may hold, so a single cheap PoW cannot pin every slot.
pub const MAX_UPLOADS_PER_MAILBOX: usize = 2;
/// In-flight downloads one mailbox may hold.
pub const MAX_DOWNLOADS_PER_MAILBOX: usize = 4;
/// After [`UPLOAD_GRACE`], an upload must have delivered at least this many bytes per second
/// elapsed, checked continuously, so trickling bytes cannot hold an upload slot.
pub const MIN_UPLOAD_BYTES_PER_SEC: u64 = 128 * 1024;
/// Production grace period before the minimum rate applies ([`AppState::upload_grace`] carries
/// the value a running server actually uses, so tests can shorten it).
pub const UPLOAD_GRACE: Duration = Duration::from_secs(15);
/// How often the progress rule is re-checked while waiting for the next chunk.
const PROGRESS_TICK: Duration = Duration::from_millis(500);
/// Bytes per read when streaming an envelope back to a client.
const DOWNLOAD_CHUNK: usize = 64 * 1024;
/// Extra proof-of-work bits demanded as the spool fills past half (up to the client cap).
const MAX_PRESSURE_BITS: u32 = 8;

/// The fewest body bytes that must have arrived `elapsed` into an upload of `declared` bytes.
pub fn required_progress(elapsed: Duration, declared: usize, grace: Duration) -> usize {
    let paid = elapsed
        .saturating_sub(grace)
        .as_secs()
        .saturating_mul(MIN_UPLOAD_BYTES_PER_SEC);
    usize::try_from(paid).unwrap_or(usize::MAX).min(declared)
}

/// How long a download may hold its slots: a grace period plus the time to send `size` bytes at
/// a modest minimum rate.
pub fn download_deadline(size: u64) -> Duration {
    Duration::from_secs(30 + size / (64 * 1024))
}

/// Time allowed to receive a body of `len` bytes at the minimum rate.
pub fn upload_deadline(len: usize, grace: Duration) -> Duration {
    grace + Duration::from_secs(u64::try_from(len).unwrap_or(u64::MAX) / MIN_UPLOAD_BYTES_PER_SEC)
}

/// First-contact proof of work: the configured base, plus one bit per 1/16 of capacity used
/// beyond half full, never above what clients will grind.
pub fn pow_difficulty_for(base: u32, fill_ratio: f64) -> u32 {
    let pressure = ((fill_ratio - 0.5).max(0.0) * 16.0).floor();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let extra = (pressure as u32).min(MAX_PRESSURE_BITS);
    base.saturating_add(extra).min(MAX_CLIENT_DIFFICULTY)
}

/// Per-mailbox in-flight request counter (used for uploads and, separately, downloads).
#[derive(Clone, Default)]
pub struct UploadTracker(Arc<Mutex<HashMap<MailboxId, usize>>>);

pub struct UploadGuard {
    tracker: UploadTracker,
    mailbox: MailboxId,
}

impl UploadTracker {
    fn try_begin(&self, mailbox: MailboxId) -> Option<UploadGuard> {
        self.try_begin_capped(mailbox, MAX_UPLOADS_PER_MAILBOX)
    }

    fn try_begin_capped(&self, mailbox: MailboxId, cap: usize) -> Option<UploadGuard> {
        let mut map = self.0.lock().ok()?;
        let count = map.entry(mailbox).or_default();
        if *count >= cap {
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
    /// Base first-contact PoW difficulty; raised automatically as the spool fills.
    pub pow_difficulty: u32,
    pub clock: Clock,
    /// Identity clients bind into every signature, e.g. the public host name.
    pub audience: Arc<str>,
    /// Bounds memory held by in-flight upload bodies (each up to ~26 MiB).
    pub upload_slots: Arc<Semaphore>,
    pub uploads_per_mailbox: UploadTracker,
    /// Bounds concurrent streaming downloads (each holds a file handle until done). Slow readers
    /// are bounded by the reverse proxy's send timeout, not here.
    pub download_slots: Arc<Semaphore>,
    pub downloads_per_mailbox: UploadTracker,
    /// Grace period before an upload must keep up [`MIN_UPLOAD_BYTES_PER_SEC`]; production uses
    /// [`UPLOAD_GRACE`], tests a shorter one.
    pub upload_grace: Duration,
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
    Internal,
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
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal", None),
            Self::Store(StoreError::MailboxFull) => {
                (StatusCode::INSUFFICIENT_STORAGE, "mailbox_full", None)
            }
            Self::Store(StoreError::DiskFull) => {
                (StatusCode::SERVICE_UNAVAILABLE, "spool_full", None)
            }
            Self::Store(StoreError::NotFound) => (StatusCode::NOT_FOUND, "not_found", None),
            Self::Store(StoreError::InProgress) => (StatusCode::CONFLICT, "in_progress", None),
            Self::Store(StoreError::Deleted) => (StatusCode::GONE, "deleted", None),
            Self::Store(StoreError::NotASpool(path)) => {
                tracing::error!(dir = %path.display(), "spool directory is not a spool");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal", None)
            }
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

/// Which browser origins may call the API (`SCRIP_SPOOL_CORS_ORIGINS`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CorsOrigins {
    /// No CORS headers: browsers on other origins cannot read replies (the default).
    #[default]
    Disabled,
    /// Any origin (`*`).
    Any,
    /// Exactly these origins, e.g. `https://guest.example.com`.
    Only(Vec<String>),
}

impl CorsOrigins {
    /// Parses the setting: empty disables CORS, `*` allows any origin, otherwise a
    /// comma-separated list of `http(s)://host[:port]` origins (no path, query or credentials).
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Ok(Self::Disabled);
        }
        if spec == "*" {
            return Ok(Self::Any);
        }
        let mut origins = Vec::new();
        for raw in spec.split(',').map(str::trim).filter(|o| !o.is_empty()) {
            let origin = raw.to_ascii_lowercase();
            let host = origin
                .strip_prefix("https://")
                .or_else(|| origin.strip_prefix("http://"));
            let valid = host.is_some_and(|h| {
                !h.is_empty()
                    && h.len() <= 255
                    && h.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
                    })
            });
            // Like every other URL gate: https, or plain http only for a loopback page.
            let plain_http_ok = origin
                .strip_prefix("http://")
                .is_none_or(is_loopback_authority);
            if !valid || !plain_http_ok || origin == "*" {
                return Err(format!(
                    "invalid CORS origin {raw:?}: expected https://host[:port] (plain http only \
                     for localhost), no path"
                ));
            }
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        if origins.is_empty() {
            return Ok(Self::Disabled);
        }
        Ok(Self::Only(origins))
    }

    /// Whether every origin is allowed (`*`), worth a loud startup warning.
    pub fn is_any(&self) -> bool {
        matches!(self, Self::Any)
    }

    /// The layer answering CORS for these origins, if any are allowed.
    pub fn layer(&self) -> Option<CorsLayer> {
        let allow = match self {
            Self::Disabled => return None,
            Self::Any => AllowOrigin::any(),
            Self::Only(list) => AllowOrigin::list(
                list.iter()
                    .filter_map(|o| HeaderValue::from_str(o).ok())
                    .collect::<Vec<_>>(),
            ),
        };
        let headers = [
            header::CONTENT_TYPE.as_str(),
            HEADER_PUBKEY,
            HEADER_TIMESTAMP,
            HEADER_SIGNATURE,
            HEADER_BODY_HASH,
            HEADER_POW,
            HEADER_TTL,
        ]
        .into_iter()
        .map(HeaderName::from_static)
        .collect::<Vec<_>>();
        Some(
            CorsLayer::new()
                .allow_origin(allow)
                .allow_methods([Method::GET, Method::PUT, Method::DELETE])
                .allow_headers(headers)
                .max_age(CORS_MAX_AGE),
        )
    }
}

/// Whether `host[:port]` names this machine: `localhost`, `127.x.x.x` or `[::1]`.
fn is_loopback_authority(authority: &str) -> bool {
    let host = if authority.starts_with('[') {
        authority.split(']').next().map(|h| format!("{h}]"))
    } else {
        authority.split(':').next().map(str::to_owned)
    };
    host.is_some_and(|h| {
        h == "localhost"
            || h == "[::1]"
            || h.parse::<std::net::Ipv4Addr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

/// How long browsers may cache a preflight answer.
pub const CORS_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// [`router`] plus CORS for browser clients on `origins` (see the module docs).
pub fn router_with_cors(state: AppState, origins: &CorsOrigins) -> Router {
    let app = router(state);
    match origins.layer() {
        Some(cors) => app.layer(cors),
        None => app,
    }
}

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/v1/mailbox/{mailbox}", get(list).put(put))
        .route("/v1/mailbox/{mailbox}/{id}", get(fetch).delete(remove))
        .layer(DefaultBodyLimit::max(max_sealed_len()))
        .layer(RequestBodyDeadlineLayer::new(BODY_DEADLINE))
        .layer(GlobalConcurrencyLimitLayer::new(MAX_CONCURRENT_REQUESTS))
        .with_state(state);
    // The health check sits outside the concurrency limit so a saturated API still answers it.
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(api)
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

/// Reads exactly `declared` body bytes, enforcing the minimum-progress rule throughout.
async fn read_body(body: Body, declared: usize, grace: Duration) -> Result<Vec<u8>, ApiError> {
    let start = Instant::now();
    let mut stream = body.into_data_stream();
    let mut out = Vec::with_capacity(declared.min(1024 * 1024));
    loop {
        if out.len() < required_progress(start.elapsed(), declared, grace) {
            return Err(ApiError::Timeout);
        }
        match tokio::time::timeout(PROGRESS_TICK, stream.next()).await {
            Err(_) => {}
            Ok(None) => break,
            Ok(Some(Err(_))) => return Err(ApiError::BadRequest("body_unreadable")),
            Ok(Some(Ok(chunk))) => {
                if out.len() + chunk.len() > declared {
                    return Err(ApiError::TooLarge);
                }
                out.extend_from_slice(&chunk);
            }
        }
    }
    if out.len() == declared {
        Ok(out)
    } else {
        Err(ApiError::BadRequest("length_mismatch"))
    }
}

async fn put(
    State(state): State<AppState>,
    Path(mailbox): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<EnvelopeMeta>), ApiError> {
    // Syntax first, so error codes never reveal which authentication check failed.
    let mailbox = parse_mailbox(&mailbox)?;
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
    let declared = header_str(&headers, header::CONTENT_LENGTH.as_str())
        .and_then(|v| v.parse::<usize>().ok())
        .ok_or(ApiError::LengthRequired)?;
    if declared > max_sealed_len() {
        return Err(ApiError::TooLarge);
    }
    if !is_well_formed_len(declared) {
        return Err(ApiError::BadRequest("bad_envelope"));
    }

    let auth = precheck(&state, &headers, &mailbox)?;
    let scope = RequestScope {
        audience: &state.audience,
        method: SpoolMethod::Put,
        subject: body_hash,
        ttl_secs,
    };
    verify_request(&auth, &scope, &mailbox, (state.clock)()).map_err(|_| ApiError::Unauthorized)?;

    if !state.store.mailbox_exists(&mailbox).await {
        let difficulty = pow_difficulty_for(state.pow_difficulty, state.store.fill_ratio().await);
        let epoch = pow::epoch_of(auth.timestamp_secs);
        let solved = header_str(&headers, HEADER_POW)
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| pow::verify(&mailbox, epoch, n, difficulty).is_ok());
        if !solved {
            return Err(ApiError::PowRequired(difficulty));
        }
    }

    let mailbox_slot = state
        .uploads_per_mailbox
        .try_begin(mailbox)
        .ok_or(ApiError::Busy)?;
    let slot = state
        .upload_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::Busy)?;
    let bytes = read_body(body, declared, state.upload_grace).await?;
    let (bytes, actual) = tokio::task::spawn_blocking(move || {
        let hash = *blake3::hash(&bytes).as_bytes();
        (bytes, hash)
    })
    .await
    .map_err(|_| ApiError::Internal)?;
    if actual != body_hash {
        return Err(ApiError::BadRequest("body_hash_mismatch"));
    }
    if !is_well_formed(&bytes) {
        return Err(ApiError::BadRequest("bad_envelope"));
    }

    // Expiry counts from the signed timestamp (never later than now), so a replay of a captured
    // request cannot mint a fresh lifetime.
    let now = (state.clock)();
    let ttl = if ttl_secs == 0 {
        MAX_TTL_SECS
    } else {
        ttl_secs.clamp(MIN_TTL_SECS, MAX_TTL_SECS)
    };
    let expires_at = auth.timestamp_secs.min(now).saturating_add(ttl);
    if expires_at <= now {
        return Err(ApiError::BadRequest("already_expired"));
    }
    // Commit in a detached task: a client hanging up mid-write cannot leave a half-applied
    // reservation or an untracked file behind.
    let store = state.store.clone();
    let meta = tokio::spawn(async move {
        // The slots travel with the body until it is durably committed, so a client that hangs up
        // cannot free capacity while its bytes are still in memory.
        let _held = (slot, mailbox_slot);
        store
            .put_hashed(mailbox, body_hash, &bytes, expires_at, now)
            .await
    })
    .await
    .map_err(|_| ApiError::Internal)??;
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
) -> Result<Response, ApiError> {
    let (mailbox, id) = (parse_mailbox(&mailbox)?, parse_id(&id)?);
    authorize(&state, &headers, &mailbox, SpoolMethod::Get, id)?;
    let mailbox_slot = state
        .downloads_per_mailbox
        .try_begin_capped(mailbox, MAX_DOWNLOADS_PER_MAILBOX)
        .ok_or(ApiError::Busy)?;
    let permit = state
        .download_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::Busy)?;
    let (file, size) = state
        .store
        .open_envelope(&mailbox, &id, (state.clock)())
        .await?;
    // Stream in fixed chunks. The slots are held while the body is being sent, but a watchdog
    // releases them after a size-scaled deadline, so a client that stops reading cannot pin
    // download capacity (it keeps only its own connection, which the reverse proxy times out).
    let held = ReleaseOnDrop(Arc::new(Mutex::new(Some((permit, mailbox_slot)))));
    let watchdog = Arc::downgrade(&held.0);
    let deadline = download_deadline(size);
    tokio::spawn(async move {
        tokio::time::sleep(deadline).await;
        if let Some(slots) = watchdog.upgrade() {
            release(&slots);
        }
    });
    let stream =
        tokio_util::io::ReaderStream::with_capacity(file, DOWNLOAD_CHUNK).map(move |chunk| {
            // Moved in so the slots are released as soon as the body finishes or is dropped.
            let _held = &held;
            chunk
        });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, size)
        .body(Body::from_stream(stream))
        .map_err(|_| ApiError::Internal)
}

/// Releases whatever download slots are still held when the response body is dropped (sent in
/// full, or the client went away), whichever of it and the watchdog comes first.
struct ReleaseOnDrop<T>(Arc<Mutex<Option<T>>>);

impl<T> Drop for ReleaseOnDrop<T> {
    fn drop(&mut self) {
        release(&self.0);
    }
}

fn release<T>(slots: &Mutex<Option<T>>) {
    // A poisoned lock still holds the slots; take them regardless.
    let mut slots = slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    slots.take();
}

async fn remove(
    State(state): State<AppState>,
    Path((mailbox, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let (mailbox, id) = (parse_mailbox(&mailbox)?, parse_id(&id)?);
    authorize(&state, &headers, &mailbox, SpoolMethod::Delete, id)?;
    let store = state.store.clone();
    let now = (state.clock)();
    tokio::spawn(async move { store.delete(&mailbox, &id, now).await })
        .await
        .map_err(|_| ApiError::Internal)??;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_scales_with_declared_length() {
        assert_eq!(upload_deadline(0, UPLOAD_GRACE), UPLOAD_GRACE);
        assert_eq!(
            upload_deadline(128 * 1024 * 10, UPLOAD_GRACE),
            UPLOAD_GRACE + Duration::from_secs(10)
        );
        assert!(upload_deadline(max_sealed_len(), UPLOAD_GRACE) < BODY_DEADLINE);
        // A shorter grace (as tests use) shortens the deadline by exactly as much.
        let short = Duration::from_millis(300);
        assert_eq!(upload_deadline(0, short), short);
        assert_eq!(
            upload_deadline(128 * 1024 * 10, UPLOAD_GRACE)
                - upload_deadline(128 * 1024 * 10, short),
            UPLOAD_GRACE - short
        );
    }

    #[test]
    fn required_progress_starts_after_the_grace() {
        let short = Duration::from_millis(300);
        assert_eq!(
            required_progress(Duration::from_millis(100), 1 << 20, short),
            0
        );
        assert_eq!(
            required_progress(Duration::from_millis(1_299), 1 << 20, short),
            0
        );
        assert_eq!(
            required_progress(Duration::from_millis(1_300), 1 << 20, short),
            128 * 1024
        );
        assert_eq!(
            required_progress(Duration::from_secs(60), 1024, short),
            1024
        );
        // Production behaviour is unchanged: nothing is due during the whole 15 s grace.
        assert_eq!(required_progress(UPLOAD_GRACE, 1 << 20, UPLOAD_GRACE), 0);
        assert_eq!(
            required_progress(UPLOAD_GRACE + Duration::from_secs(1), 1 << 20, UPLOAD_GRACE),
            128 * 1024
        );
    }

    #[test]
    fn cors_origins_parse_strictly() {
        assert_eq!(CorsOrigins::parse(""), Ok(CorsOrigins::Disabled));
        assert_eq!(CorsOrigins::parse(" , "), Ok(CorsOrigins::Disabled));
        assert_eq!(CorsOrigins::parse("*"), Ok(CorsOrigins::Any));
        assert_eq!(
            CorsOrigins::parse(
                "https://Guest.Example.com, http://localhost:5173,https://guest.example.com"
            ),
            Ok(CorsOrigins::Only(vec![
                "https://guest.example.com".into(),
                "http://localhost:5173".into()
            ]))
        );
        for ok in [
            "http://127.0.0.1:8080",
            "http://[::1]:5173",
            "http://localhost",
        ] {
            assert!(CorsOrigins::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://guest.example.com",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
            "http://10.0.0.1",
            "guest.example.com",
            "https://",
            "https://a/path",
            "https://a/",
            "https://u@a",
            "ftp://a",
            "https://a?x",
            "https://a,*",
            "null",
        ] {
            assert!(CorsOrigins::parse(bad).is_err(), "{bad}");
        }
        assert!(CorsOrigins::Disabled.layer().is_none());
        assert!(CorsOrigins::Any.layer().is_some());
        assert!(CorsOrigins::parse("*").is_ok_and(|c| c.is_any()));
        assert!(!CorsOrigins::Disabled.is_any());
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
