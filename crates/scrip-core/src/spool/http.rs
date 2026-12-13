//! The spool's HTTP API from the client side: signed `LIST`, `GET`, `PUT` and `DELETE` with
//! bounded timeouts and response sizes, and typed outcomes (proof of work is solved by the
//! caller, which caches it). Works for any mailbox the caller holds the key of: a personal
//! mesh's ([`scrip_proto::SpoolKeys`]) or a guest room's ([`scrip_proto::GuestRoomKeys`]).
//!
//! TLS uses rustls with the `ring` provider and the platform's certificate verifier (the
//! compiled-in Mozilla roots on Android); plain
//! HTTP is only ever spoken to loopback hosts (see [`SpoolUrl`]). Redirects are not followed.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use reqwest::{Client, RequestBuilder, Response, StatusCode};
use scrip_proto::MailboxCredentials;
use scrip_proto::envelope::{is_well_formed_len, max_sealed_len};
use scrip_proto::spool_auth::{
    HEADER_BODY_HASH, HEADER_POW, HEADER_PUBKEY, HEADER_SIGNATURE, HEADER_TIMESTAMP, HEADER_TTL,
    RequestScope, SpoolMethod, sign_request,
};
use serde::Deserialize;

use super::SpoolUrl;
use crate::error::{CoreError, Result};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SMALL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest `LIST` reply read (1000 entries need about 120 KiB).
const MAX_LIST_REPLY: usize = 1024 * 1024;
/// Largest error or `PUT` reply read.
const MAX_SMALL_REPLY: usize = 64 * 1024;
/// Slowest transfer rate tolerated before a request times out (bytes per second).
const MIN_RATE: u64 = 32 * 1024;

/// One envelope as `LIST` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub id: [u8; 32],
    pub size: u64,
    pub expires_at: u64,
}

#[derive(Deserialize)]
struct ListedWire {
    id: String,
    size: u64,
    expires_at: u64,
}

#[derive(Deserialize)]
struct ErrorWire {
    error: String,
    #[serde(default)]
    pow_difficulty: Option<u32>,
}

/// Why the spool refused a request, for callers deciding whether and when to retry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The mailbox or the whole spool is full, or no upload slot was free: retry later.
    Full(String),
    /// Throttled or temporarily unavailable: retry soon.
    Busy(String),
    /// Anything else (bad signature or audience, malformed request): retrying will not help.
    Rejected(String),
}

/// What a `PUT` achieved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PutOutcome {
    /// Stored (or already stored) until `expires_at`.
    Stored {
        expires_at: u64,
    },
    /// `410`: the envelope was deleted after an earlier upload of the same bytes, so it was
    /// delivered (counted apart from fresh uploads).
    AlreadyDelivered,
    /// `428`: the mailbox is new to the spool and needs this many bits of proof of work.
    PowRequired(u32),
    Refused(Refusal),
}

/// What fetching one listed envelope gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetched {
    /// The envelope, of exactly the listed size and hashing to its id.
    Bytes(Vec<u8>),
    /// `404`/`410`: gone since listing (expired or deleted). Nothing to do.
    Gone,
    /// This entry failed (refused, cut short, or not what was listed); others may still work.
    Bad(String),
}

fn net<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Spool(e.to_string())
}

/// Whether a failed send is worth one retry on a fresh connection: the connection failed
/// before a response arrived, and not because the request timed out.
fn is_transient(e: &reqwest::Error) -> bool {
    !e.is_timeout() && (e.is_connect() || e.is_request())
}

/// A request error with its whole source chain (reqwest's own message hides the cause, e.g.
/// "connection refused" or "connection reset").
fn request_error(e: &reqwest::Error) -> CoreError {
    let mut message = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    CoreError::Spool(message)
}

/// A TLS configuration using `ring` (the workspace's pinned provider) and the platform's
/// certificate verifier (on Android, compiled-in roots: see the Android [`server_verifier`]).
fn tls_config() -> Result<rustls::ClientConfig> {
    // `ring`'s provider is deprecated only for lacking post-quantum key exchange; envelopes are
    // end-to-end encrypted, so TLS here protects only metadata.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = server_verifier(provider.clone())?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(net)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// The operating system's certificate verifier.
#[cfg(not(target_os = "android"))]
fn server_verifier(
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Result<Arc<dyn rustls::client::danger::ServerCertVerifier>> {
    Ok(Arc::new(
        rustls_platform_verifier::Verifier::new(provider).map_err(net)?,
    ))
}

/// On Android the platform verifier needs a JVM handle and a Java component that an app running
/// the core in-process does not set up (it would panic on first use), so the spool is verified
/// against the Mozilla root certificates compiled in, the same roots iroh uses for its relays.
/// A certificate from a private CA installed on the phone is therefore not trusted.
#[cfg(target_os = "android")]
fn server_verifier(
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Result<Arc<dyn rustls::client::danger::ServerCertVerifier>> {
    iroh::tls::CaTlsConfig::embedded()
        .server_cert_verifier(provider)
        .map_err(net)
}

pub(crate) fn now_secs() -> u64 {
    u64::try_from(crate::engine::now_ms() / 1000).unwrap_or(0)
}

/// Time allowed for a transfer of `bytes`.
fn transfer_timeout(bytes: u64) -> Duration {
    SMALL_REQUEST_TIMEOUT + Duration::from_secs(bytes / MIN_RATE)
}

#[derive(Clone)]
pub struct SpoolHttp {
    client: Client,
    url: SpoolUrl,
}

impl std::fmt::Debug for SpoolHttp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpoolHttp")
            .field("url", &self.url.as_str())
            .finish_non_exhaustive()
    }
}

impl SpoolHttp {
    pub fn new(url: SpoolUrl) -> Result<Self> {
        let client = Client::builder()
            .tls_backend_preconfigured(tls_config()?)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("scrip/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(net)?;
        Ok(Self { client, url })
    }

    pub fn url(&self) -> &SpoolUrl {
        &self.url
    }

    /// Sends the request `build` makes; on a connection-level failure before any response (for
    /// example a pooled keep-alive connection the spool closed just as it was reused, which
    /// happens after every refused upload, since the spool closes connections whose body it did
    /// not read), builds it again and retries once, on a fresh connection. Timeouts are not
    /// retried. Every spool request is safe to repeat: `LIST`/`GET` read, and `PUT` is
    /// idempotent by content hash.
    async fn send<F>(&self, build: F) -> Result<Response>
    where
        F: Fn() -> Result<RequestBuilder>,
    {
        match build()?.send().await {
            Ok(resp) => Ok(resp),
            Err(e) if is_transient(&e) => {
                tracing::debug!(error = %request_error(&e), "retrying a spool request once");
                build()?.send().await.map_err(|e| request_error(&e))
            }
            Err(e) => Err(request_error(&e)),
        }
    }

    fn signed<K: MailboxCredentials + ?Sized>(
        &self,
        req: RequestBuilder,
        keys: &K,
        method: SpoolMethod,
        subject: [u8; 32],
        ttl_secs: u64,
        timestamp: u64,
    ) -> Result<RequestBuilder> {
        let scope = RequestScope {
            audience: self.url.audience(),
            method,
            subject,
            ttl_secs,
        };
        let auth = sign_request(keys.signing_key(), &scope, timestamp)?;
        Ok(req
            .header(HEADER_PUBKEY, auth.pubkey_hex())
            .header(HEADER_TIMESTAMP, auth.timestamp_secs.to_string())
            .header(HEADER_SIGNATURE, auth.signature_hex()))
    }

    /// Lists the mailbox's live envelopes.
    pub async fn list<K: MailboxCredentials + ?Sized>(&self, keys: &K) -> Result<Vec<Listed>> {
        let url = self.url.mailbox(&keys.mailbox_id(), None);
        let resp = self
            .send(|| {
                self.signed(
                    self.client.get(&url).timeout(SMALL_REQUEST_TIMEOUT),
                    keys,
                    SpoolMethod::List,
                    [0; 32],
                    0,
                    now_secs(),
                )
            })
            .await?;
        if !resp.status().is_success() {
            return Err(refusal_error(resp).await);
        }
        let body = read_capped(resp, MAX_LIST_REPLY).await?;
        let wire: Vec<ListedWire> = serde_json::from_slice(&body).map_err(net)?;
        Ok(wire
            .into_iter()
            .filter_map(|w| {
                let mut id = [0u8; 32];
                hex::decode_to_slice(&w.id, &mut id).ok()?;
                Some(Listed {
                    id,
                    size: w.size,
                    expires_at: w.expires_at,
                })
            })
            .collect())
    }

    /// Downloads one envelope, refusing anything but a well-formed envelope of the listed size
    /// whose BLAKE3 hash is its id (so a spool cannot substitute bytes). Only a failure to reach
    /// the spool at all is an error; a problem with this entry is [`Fetched::Bad`].
    pub async fn get<K: MailboxCredentials + ?Sized>(
        &self,
        keys: &K,
        listed: &Listed,
    ) -> Result<Fetched> {
        let Some(size) = usize::try_from(listed.size)
            .ok()
            .filter(|&s| is_well_formed_len(s))
        else {
            return Ok(Fetched::Bad("listed envelope has an invalid size".into()));
        };
        let url = self
            .url
            .mailbox(&keys.mailbox_id(), Some(&hex::encode(listed.id)));
        let resp = self
            .send(|| {
                self.signed(
                    self.client.get(&url).timeout(transfer_timeout(listed.size)),
                    keys,
                    SpoolMethod::Get,
                    listed.id,
                    0,
                    now_secs(),
                )
            })
            .await?;
        match resp.status() {
            StatusCode::NOT_FOUND | StatusCode::GONE => return Ok(Fetched::Gone),
            s if !s.is_success() => {
                return Ok(Fetched::Bad(match refusal(resp).await {
                    Refusal::Full(m) | Refusal::Busy(m) | Refusal::Rejected(m) => m,
                }));
            }
            _ => {}
        }
        let bytes = match read_capped(resp, size).await {
            Ok(bytes) => bytes,
            Err(e) => return Ok(Fetched::Bad(e.to_string())),
        };
        if bytes.len() != size || *blake3::hash(&bytes).as_bytes() != listed.id {
            return Ok(Fetched::Bad(
                "the spool returned different bytes than listed".into(),
            ));
        }
        Ok(Fetched::Bytes(bytes))
    }

    /// Uploads a sealed envelope signed at `timestamp`, with a proof-of-work nonce for that
    /// timestamp's epoch if one is known. Only a failure to reach the spool is an error.
    pub async fn put<K: MailboxCredentials + ?Sized>(
        &self,
        keys: &K,
        envelope: Bytes,
        timestamp: u64,
        pow_nonce: Option<u64>,
    ) -> Result<PutOutcome> {
        self.put_with_ttl(keys, envelope, timestamp, pow_nonce, 0)
            .await
    }

    /// [`SpoolHttp::put`] asking the spool to keep the envelope for `ttl_secs` (signed; the
    /// spool clamps it to its own range), or its default lifetime when `ttl_secs` is 0.
    pub async fn put_with_ttl<K: MailboxCredentials + ?Sized>(
        &self,
        keys: &K,
        envelope: Bytes,
        timestamp: u64,
        pow_nonce: Option<u64>,
        ttl_secs: u64,
    ) -> Result<PutOutcome> {
        if envelope.len() > max_sealed_len() {
            return Err(CoreError::Spool("envelope is too large".into()));
        }
        let hash = *blake3::hash(&envelope).as_bytes();
        let url = self.url.mailbox(&keys.mailbox_id(), None);
        let timeout = transfer_timeout(u64::try_from(envelope.len()).unwrap_or(u64::MAX));
        // A retry keeps `timestamp`: the proof-of-work nonce belongs to its epoch.
        let resp = self
            .send(|| {
                let mut req = self
                    .client
                    .put(&url)
                    .timeout(timeout)
                    .header(HEADER_BODY_HASH, hex::encode(hash))
                    .body(envelope.clone());
                if let Some(nonce) = pow_nonce {
                    req = req.header(HEADER_POW, nonce.to_string());
                }
                if ttl_secs > 0 {
                    req = req.header(HEADER_TTL, ttl_secs.to_string());
                }
                self.signed(req, keys, SpoolMethod::Put, hash, ttl_secs, timestamp)
            })
            .await?;
        Ok(match resp.status() {
            StatusCode::CREATED => {
                let body = read_capped(resp, MAX_SMALL_REPLY).await?;
                let stored: ListedWire = serde_json::from_slice(&body).map_err(net)?;
                PutOutcome::Stored {
                    expires_at: stored.expires_at,
                }
            }
            StatusCode::GONE => PutOutcome::AlreadyDelivered,
            StatusCode::PRECONDITION_REQUIRED => {
                PutOutcome::PowRequired(error_wire(resp).await.pow_difficulty.unwrap_or(u32::MAX))
            }
            _ => PutOutcome::Refused(refusal(resp).await),
        })
    }
}

impl SpoolHttp {
    /// Deletes one envelope. `Ok(true)` when deleted, `Ok(false)` when it was already gone
    /// (expired or deleted); a refusal is an error.
    pub async fn delete<K: MailboxCredentials + ?Sized>(
        &self,
        keys: &K,
        id: &[u8; 32],
    ) -> Result<bool> {
        let url = self.url.mailbox(&keys.mailbox_id(), Some(&hex::encode(id)));
        let resp = self
            .send(|| {
                self.signed(
                    self.client.delete(&url).timeout(SMALL_REQUEST_TIMEOUT),
                    keys,
                    SpoolMethod::Delete,
                    *id,
                    0,
                    now_secs(),
                )
            })
            .await?;
        match resp.status() {
            StatusCode::NO_CONTENT | StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND | StatusCode::GONE => Ok(false),
            _ => Err(refusal_error(resp).await),
        }
    }
}

/// Reads at most `cap` bytes of a response body; more is an error.
async fn read_capped(mut resp: Response, cap: usize) -> Result<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|len| len > u64::try_from(cap).unwrap_or(u64::MAX))
    {
        return Err(CoreError::Spool("the spool's reply is too large".into()));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(net)? {
        if out.len().saturating_add(chunk.len()) > cap {
            return Err(CoreError::Spool("the spool's reply is too large".into()));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn error_wire(resp: Response) -> ErrorWire {
    let status = resp.status();
    read_capped(resp, MAX_SMALL_REPLY)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<ErrorWire>(&b).ok())
        .unwrap_or_else(|| ErrorWire {
            error: status.to_string(),
            pow_difficulty: None,
        })
}

/// Classifies a refusal by status and error code.
async fn refusal(resp: Response) -> Refusal {
    let status = resp.status();
    // Error codes come from the server; keep them short and printable.
    let code: String = error_wire(resp)
        .await
        .error
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(64)
        .collect();
    match status {
        StatusCode::INSUFFICIENT_STORAGE => Refusal::Full(format!("mailbox full ({code})")),
        StatusCode::SERVICE_UNAVAILABLE if code == "spool_full" => {
            Refusal::Full("the spool is full".into())
        }
        StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::TOO_MANY_REQUESTS
        | StatusCode::REQUEST_TIMEOUT
        | StatusCode::CONFLICT
        | StatusCode::BAD_GATEWAY
        | StatusCode::GATEWAY_TIMEOUT => Refusal::Busy(format!("spool busy ({code})")),
        StatusCode::UNAUTHORIZED => Refusal::Rejected(
            "the spool refused the signature (its SCRIP_SPOOL_AUDIENCE must be the URL's host \
             name, and this device's clock must be right)"
                .into(),
        ),
        StatusCode::PAYLOAD_TOO_LARGE => Refusal::Rejected("envelope too large".into()),
        s => Refusal::Rejected(format!("spool answered {s} ({code})")),
    }
}

async fn refusal_error(resp: Response) -> CoreError {
    match refusal(resp).await {
        Refusal::Full(m) | Refusal::Busy(m) | Refusal::Rejected(m) => CoreError::Spool(m),
    }
}
