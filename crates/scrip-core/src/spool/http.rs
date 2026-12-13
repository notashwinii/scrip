//! The spool's HTTP API from the client side: signed `LIST`, `GET` and `PUT` with bounded
//! timeouts and response sizes, first-contact proof of work, and typed refusals.
//!
//! TLS uses rustls with the `ring` provider and the platform's certificate verifier; plain
//! HTTP is only ever spoken to loopback hosts (see [`SpoolUrl`]). Redirects are not followed.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use reqwest::{Client, RequestBuilder, Response, StatusCode};
use scrip_proto::SpoolKeys;
use scrip_proto::envelope::{is_well_formed_len, max_sealed_len};
use scrip_proto::pow::{self, MAX_CLIENT_DIFFICULTY};
use scrip_proto::spool_auth::{
    HEADER_BODY_HASH, HEADER_POW, HEADER_PUBKEY, HEADER_SIGNATURE, HEADER_TIMESTAMP, RequestScope,
    SpoolMethod, sign_request,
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
    /// Stored (or already stored) until `expires_at`. `pow` tells whether proof of work was
    /// needed.
    Stored {
        expires_at: u64,
        pow: bool,
    },
    /// The envelope was deleted after an earlier upload: it was delivered.
    AlreadyDelivered,
    Refused(Refusal),
}

fn net<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Spool(e.to_string())
}

/// A TLS configuration using `ring` (the workspace's pinned provider) and the platform's
/// certificate verifier.
fn tls_config() -> Result<rustls::ClientConfig> {
    // `ring`'s provider is deprecated only for lacking post-quantum key exchange; envelopes are
    // end-to-end encrypted, so TLS here protects only metadata.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone()).map_err(net)?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(net)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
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

    fn signed(
        &self,
        req: RequestBuilder,
        keys: &SpoolKeys,
        method: SpoolMethod,
        subject: [u8; 32],
        timestamp: u64,
    ) -> Result<RequestBuilder> {
        let scope = RequestScope {
            audience: self.url.audience(),
            method,
            subject,
            ttl_secs: 0,
        };
        let auth = sign_request(&keys.signing_key, &scope, timestamp)?;
        Ok(req
            .header(HEADER_PUBKEY, auth.pubkey_hex())
            .header(HEADER_TIMESTAMP, auth.timestamp_secs.to_string())
            .header(HEADER_SIGNATURE, auth.signature_hex()))
    }

    /// Lists the mailbox's live envelopes.
    pub async fn list(&self, keys: &SpoolKeys) -> Result<Vec<Listed>> {
        let url = self.url.mailbox(&keys.mailbox_id, None);
        let req = self.signed(
            self.client.get(url).timeout(SMALL_REQUEST_TIMEOUT),
            keys,
            SpoolMethod::List,
            [0; 32],
            now_secs(),
        )?;
        let resp = req.send().await.map_err(net)?;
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
    /// whose BLAKE3 hash is its id (so a spool cannot substitute bytes).
    pub async fn get(&self, keys: &SpoolKeys, listed: &Listed) -> Result<Vec<u8>> {
        let size = usize::try_from(listed.size).map_err(net)?;
        if !is_well_formed_len(size) {
            return Err(CoreError::Spool(
                "listed envelope has an invalid size".into(),
            ));
        }
        let url = self
            .url
            .mailbox(&keys.mailbox_id, Some(&hex::encode(listed.id)));
        let req = self.signed(
            self.client.get(url).timeout(transfer_timeout(listed.size)),
            keys,
            SpoolMethod::Get,
            listed.id,
            now_secs(),
        )?;
        let resp = req.send().await.map_err(net)?;
        if !resp.status().is_success() {
            return Err(refusal_error(resp).await);
        }
        let bytes = read_capped(resp, size).await?;
        if bytes.len() != size || *blake3::hash(&bytes).as_bytes() != listed.id {
            return Err(CoreError::Spool(
                "the spool returned different bytes than listed".into(),
            ));
        }
        Ok(bytes)
    }

    /// Uploads a sealed envelope, solving first-contact proof of work (off the async runtime)
    /// when the spool asks for it, up to [`MAX_CLIENT_DIFFICULTY`] bits.
    pub async fn put(&self, keys: &SpoolKeys, envelope: Bytes) -> Result<PutOutcome> {
        if envelope.len() > max_sealed_len() {
            return Err(CoreError::Spool("envelope is too large".into()));
        }
        let hash = *blake3::hash(&envelope).as_bytes();
        let mut pow: Option<(u64, u64)> = None;
        for _ in 0..2 {
            let timestamp = pow.map_or_else(now_secs, |(ts, _)| ts);
            let mut req = self
                .client
                .put(self.url.mailbox(&keys.mailbox_id, None))
                .timeout(transfer_timeout(
                    u64::try_from(envelope.len()).unwrap_or(u64::MAX),
                ))
                .header(HEADER_BODY_HASH, hex::encode(hash))
                .body(envelope.clone());
            if let Some((_, nonce)) = pow {
                req = req.header(HEADER_POW, nonce.to_string());
            }
            let resp = self
                .signed(req, keys, SpoolMethod::Put, hash, timestamp)?
                .send()
                .await
                .map_err(net)?;
            match resp.status() {
                StatusCode::CREATED => {
                    let body = read_capped(resp, MAX_SMALL_REPLY).await?;
                    let stored: ListedWire = serde_json::from_slice(&body).map_err(net)?;
                    return Ok(PutOutcome::Stored {
                        expires_at: stored.expires_at,
                        pow: pow.is_some(),
                    });
                }
                StatusCode::GONE => return Ok(PutOutcome::AlreadyDelivered),
                StatusCode::PRECONDITION_REQUIRED if pow.is_none() => {
                    let wire = error_wire(resp).await;
                    let bits = wire.pow_difficulty.unwrap_or(u32::MAX);
                    if bits > MAX_CLIENT_DIFFICULTY {
                        return Ok(PutOutcome::Refused(Refusal::Rejected(format!(
                            "the spool demands {bits} bits of proof of work (at most \
                             {MAX_CLIENT_DIFFICULTY} are solved)"
                        ))));
                    }
                    // Solve for the timestamp the retry will be signed with.
                    let timestamp = now_secs();
                    let mailbox = keys.mailbox_id;
                    let nonce = tokio::task::spawn_blocking(move || {
                        pow::solve(&mailbox, pow::epoch_of(timestamp), bits)
                    })
                    .await
                    .map_err(net)?
                    .ok_or_else(|| CoreError::Spool("proof of work is unsolvable".into()))?;
                    pow = Some((timestamp, nonce));
                }
                _ => return Ok(PutOutcome::Refused(refusal(resp).await)),
            }
        }
        Ok(PutOutcome::Refused(Refusal::Rejected(
            "the spool kept asking for proof of work".into(),
        )))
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
