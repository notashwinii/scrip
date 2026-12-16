//! End-to-end Blind Spool tests over a real loopback TCP socket.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use reqwest::{Client, RequestBuilder, Response, StatusCode};
use scrip_proto::envelope::{max_sealed_len, open, seal};
use scrip_proto::pow::{POW_EPOCH_SECS, epoch_of};
use scrip_proto::spool_auth::{
    HEADER_PUBKEY, HEADER_SIGNATURE, HEADER_TIMESTAMP, RequestScope, SpoolMethod, sign_request,
};
use scrip_proto::{MeshSecret, pow};
use scrip_spool_server::http::{
    HEADER_BODY_HASH, HEADER_POW, HEADER_TTL, MAX_TTL_SECS, UPLOAD_GRACE, UploadTracker,
};
use scrip_spool_server::{AppState, CorsOrigins, Store, StoreLimits, router_with_cors};
use serde_json::Value;
use tokio::sync::Semaphore;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const START: u64 = 1_800_000_000;
const DIFFICULTY: u32 = 8;
const AUDIENCE: &str = "spool.test";
const LIMITS: StoreLimits = StoreLimits {
    max_mailbox_bytes: 200 * 1024 * 1024,
    max_mailbox_entries: 1000,
    max_total_entries: 100_000,
    max_total_bytes: 1024 * 1024 * 1024,
};

/// iroh elsewhere in the workspace unifies reqwest onto provider-less rustls, so tests pick
/// one. These tests speak plain HTTP over loopback, so the classic ring provider (deprecated
/// only for lacking post-quantum key exchange) is fine here.
#[allow(deprecated)]
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

struct Harness {
    base: String,
    now: Arc<AtomicU64>,
    http: Client,
}

impl Harness {
    async fn start(
        dir: &Path,
        limits: StoreLimits,
        now: Arc<AtomicU64>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_with_cors(dir, limits, now, &CorsOrigins::Disabled, UPLOAD_GRACE).await
    }

    async fn start_with_cors(
        dir: &Path,
        limits: StoreLimits,
        now: Arc<AtomicU64>,
        cors: &CorsOrigins,
        upload_grace: std::time::Duration,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        install_crypto_provider();
        let clock_now = now.clone();
        let store = Arc::new(Store::open(dir, limits, now.load(Ordering::SeqCst)).await?);
        let app = router_with_cors(
            AppState {
                store,
                pow_difficulty: DIFFICULTY,
                clock: Arc::new(move || clock_now.load(Ordering::SeqCst)),
                audience: AUDIENCE.into(),
                upload_slots: Arc::new(Semaphore::new(4)),
                uploads_per_mailbox: UploadTracker::default(),
                download_slots: Arc::new(Semaphore::new(8)),
                downloads_per_mailbox: UploadTracker::default(),
                upload_grace,
            },
            cors,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self {
            base,
            now,
            http: Client::new(),
        })
    }

    fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn url(&self, mesh: &MeshSecret, id: Option<&str>) -> String {
        let mb = mesh.mailbox_id().to_hex();
        match id {
            Some(id) => format!("{}/v1/mailbox/{mb}/{id}", self.base),
            None => format!("{}/v1/mailbox/{mb}", self.base),
        }
    }

    fn signed(
        &self,
        req: RequestBuilder,
        mesh: &MeshSecret,
        scope: &RequestScope<'_>,
    ) -> Result<RequestBuilder, Box<dyn std::error::Error>> {
        let auth = sign_request(&mesh.mailbox_signing_key(), scope, self.now())?;
        Ok(req
            .header(HEADER_PUBKEY, auth.pubkey_hex())
            .header(HEADER_TIMESTAMP, auth.timestamp_secs.to_string())
            .header(HEADER_SIGNATURE, auth.signature_hex()))
    }

    fn solve(&self, mesh: &MeshSecret) -> Result<u64, Box<dyn std::error::Error>> {
        Ok(pow::solve(&mesh.mailbox_id(), epoch_of(self.now()), DIFFICULTY).ok_or("unsolvable")?)
    }

    async fn put(
        &self,
        mesh: &MeshSecret,
        body: Vec<u8>,
        ttl: Option<u64>,
        pow_nonce: Option<u64>,
    ) -> Result<Response, Box<dyn std::error::Error>> {
        let scope = RequestScope {
            audience: AUDIENCE,
            method: SpoolMethod::Put,
            subject: *blake3::hash(&body).as_bytes(),
            ttl_secs: ttl.unwrap_or(0),
        };
        let mut req = self
            .signed(self.http.put(self.url(mesh, None)), mesh, &scope)?
            .header(HEADER_BODY_HASH, hex::encode(scope.subject));
        if let Some(t) = ttl {
            req = req.header(HEADER_TTL, t.to_string());
        }
        if let Some(n) = pow_nonce {
            req = req.header(HEADER_POW, n.to_string());
        }
        Ok(req.body(body).send().await?)
    }

    async fn list(&self, mesh: &MeshSecret) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        let scope = list_scope();
        let resp = self
            .signed(self.http.get(self.url(mesh, None)), mesh, &scope)?
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        Ok(resp.json().await?)
    }
}

fn list_scope() -> RequestScope<'static> {
    RequestScope {
        audience: AUDIENCE,
        method: SpoolMethod::List,
        subject: [0; 32],
        ttl_secs: 0,
    }
}

fn put_scope(body: &[u8]) -> RequestScope<'static> {
    RequestScope {
        audience: AUDIENCE,
        method: SpoolMethod::Put,
        subject: *blake3::hash(body).as_bytes(),
        ttl_secs: 0,
    }
}

fn id_scope(method: SpoolMethod, id: [u8; 32]) -> RequestScope<'static> {
    RequestScope {
        audience: AUDIENCE,
        method,
        subject: id,
        ttl_secs: 0,
    }
}

fn id_bytes(hex_id: &str) -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex_id, &mut out)?;
    Ok(out)
}

fn sealed(mesh: &MeshSecret, msg: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    Ok(seal(&mesh.envelope_key(), &mesh.mailbox_id(), msg)?)
}

async fn harness(
    limits: StoreLimits,
) -> Result<(Harness, tempfile::TempDir), Box<dyn std::error::Error>> {
    harness_with_grace(limits, UPLOAD_GRACE).await
}

/// The same harness with a short upload grace, for the trickle test: the production 15 s grace
/// would make it wait a quarter of a minute for an answer the rule gives within a second or two.
async fn harness_with_grace(
    limits: StoreLimits,
    grace: std::time::Duration,
) -> Result<(Harness, tempfile::TempDir), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let h = Harness::start_with_cors(
        dir.path(),
        limits,
        Arc::new(AtomicU64::new(START)),
        &CorsOrigins::Disabled,
        grace,
    )
    .await?;
    Ok((h, dir))
}

/// Sender drops while the receiver is asleep; receiver later drains, decrypts and purges.
#[tokio::test]
async fn async_handoff_put_list_get_delete() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let envelope = sealed(&mesh, b"clipboard: hello from laptop")?;

    let resp = h.put(&mesh, envelope.clone(), None, None).await?;
    assert_eq!(resp.status(), StatusCode::PRECONDITION_REQUIRED);
    let body: Value = resp.json().await?;
    assert_eq!(body["pow_difficulty"], DIFFICULTY);

    let resp = h
        .put(&mesh, envelope.clone(), None, Some(h.solve(&mesh)?))
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    // Mailbox now known: no further PoW, and identical re-upload is idempotent.
    assert_eq!(
        h.put(&mesh, envelope.clone(), None, None).await?.status(),
        StatusCode::CREATED
    );

    let phone = MeshSecret::from_bytes(*mesh.as_bytes());
    let listed = h.list(&phone).await?;
    assert_eq!(listed.len(), 1);
    let id_hex = listed[0]["id"].as_str().ok_or("missing id")?.to_owned();
    let id = id_bytes(&id_hex)?;

    let resp = h
        .signed(
            h.http.get(h.url(&phone, Some(&id_hex))),
            &phone,
            &id_scope(SpoolMethod::Get, id),
        )?
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let fetched = resp.bytes().await?;
    assert_eq!(
        open(&phone.envelope_key(), &mesh.mailbox_id(), &fetched)?,
        b"clipboard: hello from laptop"
    );

    let resp = h
        .signed(
            h.http.delete(h.url(&phone, Some(&id_hex))),
            &phone,
            &id_scope(SpoolMethod::Delete, id),
        )?
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(h.list(&phone).await?.is_empty());
    Ok(())
}

/// Finished downloads give their slots back at once, not when the stall watchdog fires.
#[tokio::test]
async fn completed_downloads_release_their_slots() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let envelope = sealed(&mesh, b"fetched many times")?;
    let resp = h.put(&mesh, envelope, None, Some(h.solve(&mesh)?)).await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id_hex = h.list(&mesh).await?[0]["id"]
        .as_str()
        .ok_or("missing id")?
        .to_owned();
    let id = id_bytes(&id_hex)?;
    // More sequential fetches than the per-mailbox and global download caps.
    for _ in 0..12 {
        let resp = h
            .signed(
                h.http.get(h.url(&mesh, Some(&id_hex))),
                &mesh,
                &id_scope(SpoolMethod::Get, id),
            )?
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        resp.bytes().await?;
    }
    Ok(())
}

#[tokio::test]
async fn rejects_unsigned_forged_replayed_and_tampered_requests() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let attacker = MeshSecret::generate()?;

    assert_eq!(
        h.http.get(h.url(&mesh, None)).send().await?.status(),
        StatusCode::UNAUTHORIZED
    );

    // Attacker signs with their own key against the victim's mailbox.
    let auth = sign_request(&attacker.mailbox_signing_key(), &list_scope(), h.now())?;
    let resp = h
        .http
        .get(h.url(&mesh, None))
        .header(HEADER_PUBKEY, auth.pubkey_hex())
        .header(HEADER_TIMESTAMP, auth.timestamp_secs.to_string())
        .header(HEADER_SIGNATURE, auth.signature_hex())
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Signed for a different spool.
    let foreign = RequestScope {
        audience: "other.spool",
        ..list_scope()
    };
    let resp = h
        .signed(h.http.get(h.url(&mesh, None)), &mesh, &foreign)?
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Body swapped after signing (declared hash = signed hash, or = the swapped body's hash),
    // and TTL header rewritten after signing.
    let nonce = h.solve(&mesh)?;
    let signed_body = sealed(&mesh, b"signed")?;
    let scope = RequestScope {
        audience: AUDIENCE,
        method: SpoolMethod::Put,
        subject: *blake3::hash(&signed_body).as_bytes(),
        ttl_secs: 3600,
    };
    let swapped_body = sealed(&mesh, b"swapped")?;
    let swapped = h
        .signed(h.http.put(h.url(&mesh, None)), &mesh, &scope)?
        .header(HEADER_BODY_HASH, hex::encode(scope.subject))
        .header(HEADER_POW, nonce.to_string())
        .header(HEADER_TTL, "3600")
        .body(swapped_body.clone())
        .send()
        .await?;
    assert_eq!(swapped.status(), StatusCode::BAD_REQUEST);
    let body: Value = swapped.json().await?;
    assert_eq!(body["error"], "body_hash_mismatch");
    let rehashed = h
        .signed(h.http.put(h.url(&mesh, None)), &mesh, &scope)?
        .header(
            HEADER_BODY_HASH,
            hex::encode(blake3::hash(&swapped_body).as_bytes()),
        )
        .header(HEADER_POW, nonce.to_string())
        .header(HEADER_TTL, "3600")
        .body(swapped_body)
        .send()
        .await?;
    assert_eq!(rehashed.status(), StatusCode::UNAUTHORIZED);
    let ttl_tampered = h
        .signed(h.http.put(h.url(&mesh, None)), &mesh, &scope)?
        .header(HEADER_BODY_HASH, hex::encode(scope.subject))
        .header(HEADER_POW, nonce.to_string())
        .header(HEADER_TTL, "60")
        .body(signed_body)
        .send()
        .await?;
    assert_eq!(ttl_tampered.status(), StatusCode::UNAUTHORIZED);

    // A valid request captured and replayed after the window closes.
    let req = h.signed(h.http.get(h.url(&mesh, None)), &mesh, &list_scope())?;
    h.now.fetch_add(121, Ordering::SeqCst);
    assert_eq!(req.send().await?.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn cannot_read_or_delete_another_mailboxs_envelope() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let victim = MeshSecret::generate()?;
    let attacker = MeshSecret::generate()?;
    let resp = h
        .put(
            &victim,
            sealed(&victim, b"private")?,
            None,
            Some(h.solve(&victim)?),
        )
        .await?;
    let meta: Value = resp.json().await?;
    let id_hex = meta["id"].as_str().ok_or("id")?.to_owned();
    let id = id_bytes(&id_hex)?;
    // The attacker addresses the victim's envelope id under their own (valid) mailbox.
    let resp = h
        .signed(
            h.http.get(h.url(&attacker, Some(&id_hex))),
            &attacker,
            &id_scope(SpoolMethod::Get, id),
        )?
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = h
        .signed(
            h.http.delete(h.url(&attacker, Some(&id_hex))),
            &attacker,
            &id_scope(SpoolMethod::Delete, id),
        )?
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(h.list(&victim).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn ttl_is_clamped_and_expired_envelopes_disappear() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let resp = h
        .put(
            &mesh,
            sealed(&mesh, b"guest")?,
            Some(3600),
            Some(h.solve(&mesh)?),
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let meta: Value = h
        .put(&mesh, sealed(&mesh, b"mesh")?, Some(99_999_999), None)
        .await?
        .json()
        .await?;
    assert_eq!(meta["expires_at"], START + MAX_TTL_SECS);
    let meta: Value = h
        .put(&mesh, sealed(&mesh, b"short")?, Some(1), None)
        .await?
        .json()
        .await?;
    assert_eq!(meta["expires_at"], START + 60);

    h.now.fetch_add(3600, Ordering::SeqCst);
    assert_eq!(h.list(&mesh).await?.len(), 1);
    h.now.store(START + MAX_TTL_SECS, Ordering::SeqCst);
    assert!(h.list(&mesh).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn retried_put_after_expiry_is_delivered_again() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let envelope = sealed(&mesh, b"retry me")?;
    h.put(&mesh, envelope.clone(), Some(60), Some(h.solve(&mesh)?))
        .await?;
    h.now.fetch_add(100, Ordering::SeqCst);
    // No sweep has run; the mailbox still "exists" so no PoW is needed.
    let meta: Value = h
        .put(&mesh, envelope, Some(3600), None)
        .await?
        .json()
        .await?;
    assert_eq!(meta["expires_at"], START + 100 + 3600);
    assert_eq!(h.list(&mesh).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn pow_from_a_previous_epoch_cannot_revive_a_mailbox() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let old_nonce = h.solve(&mesh)?;
    h.now.fetch_add(POW_EPOCH_SECS, Ordering::SeqCst);
    let mailbox = mesh.mailbox_id();
    // Only assert if the stale nonce genuinely misses the new epoch's target.
    if pow::verify(&mailbox, epoch_of(h.now()), old_nonce, DIFFICULTY).is_err() {
        let resp = h
            .put(&mesh, sealed(&mesh, b"x")?, None, Some(old_nonce))
            .await?;
        assert_eq!(resp.status(), StatusCode::PRECONDITION_REQUIRED);
    }
    let resp = h
        .put(&mesh, sealed(&mesh, b"x")?, None, Some(h.solve(&mesh)?))
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    Ok(())
}

#[tokio::test]
async fn rejects_malformed_oversized_and_over_quota_uploads() -> TestResult {
    let limits = StoreLimits {
        max_mailbox_bytes: 10_000,
        max_mailbox_entries: 1000,
        max_total_entries: 100_000,
        max_total_bytes: 1_000_000,
    };
    let (h, _dir) = harness(limits).await?;
    let mesh = MeshSecret::generate()?;
    let nonce = h.solve(&mesh)?;

    // Tiny junk and wrong-version bodies never reach storage.
    for junk in [vec![1u8], vec![0xFF; 4137]] {
        let resp = h.put(&mesh, junk, None, Some(nonce)).await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: Value = resp.json().await?;
        assert_eq!(body["error"], "bad_envelope");
    }

    // Declared length beyond the maximum is refused with the JSON contract.
    let oversized = vec![1u8; max_sealed_len() + 1];
    let scope = put_scope(&oversized);
    let resp = h
        .signed(h.http.put(h.url(&mesh, None)), &mesh, &scope)?
        .header(HEADER_BODY_HASH, hex::encode(scope.subject))
        .header(HEADER_POW, nonce.to_string())
        .body(oversized)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body: Value = resp.json().await?;
    assert_eq!(body["error"], "too_large");

    assert_eq!(
        h.put(&mesh, sealed(&mesh, b"a")?, None, Some(nonce))
            .await?
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        h.put(&mesh, sealed(&mesh, b"b")?, None, None)
            .await?
            .status(),
        StatusCode::CREATED
    );
    let resp = h.put(&mesh, sealed(&mesh, b"c")?, None, None).await?;
    assert_eq!(resp.status(), StatusCode::INSUFFICIENT_STORAGE);

    let resp = h
        .http
        .get(format!("{}/v1/mailbox/not-hex", h.base))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        h.http
            .get(format!("{}/healthz", h.base))
            .send()
            .await?
            .status(),
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn envelopes_survive_a_server_restart() -> TestResult {
    let dir = tempfile::tempdir()?;
    let now = Arc::new(AtomicU64::new(START));
    let mesh = MeshSecret::generate()?;
    {
        let h = Harness::start(dir.path(), LIMITS, now.clone()).await?;
        let resp = h
            .put(
                &mesh,
                sealed(&mesh, b"durable")?,
                None,
                Some(h.solve(&mesh)?),
            )
            .await?;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }
    let h = Harness::start(dir.path(), LIMITS, now).await?;
    let listed = h.list(&mesh).await?;
    assert_eq!(listed.len(), 1);
    // The restarted spool still knows the mailbox, so no fresh PoW is needed.
    assert_eq!(
        h.put(&mesh, sealed(&mesh, b"more")?, None, None)
            .await?
            .status(),
        StatusCode::CREATED
    );
    Ok(())
}

/// A chunked upload has no `Content-Length`, so it is refused before any body byte is read.
#[tokio::test]
async fn put_without_declared_length_is_refused() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let scope = put_scope(b"x");
    let auth = sign_request(&mesh.mailbox_signing_key(), &scope, h.now())?;
    let addr = h.base.trim_start_matches("http://");
    let mut sock = tokio::net::TcpStream::connect(addr).await?;
    let request = format!(
        "PUT /v1/mailbox/{} HTTP/1.1\r\nHost: {addr}\r\n{HEADER_PUBKEY}: {}\r\n{HEADER_TIMESTAMP}: {}\r\n\
         {HEADER_SIGNATURE}: {}\r\n{HEADER_POW}: {}\r\n{HEADER_BODY_HASH}: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
         1\r\nx\r\n0\r\n\r\n",
        mesh.mailbox_id().to_hex(),
        auth.pubkey_hex(),
        auth.timestamp_secs,
        auth.signature_hex(),
        h.solve(&mesh)?,
        hex::encode(scope.subject),
    );
    sock.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    sock.read_to_string(&mut response).await?;
    assert!(response.starts_with("HTTP/1.1 411"), "{response}");
    assert!(response.contains("length_required"));
    Ok(())
}

/// A captured upload replayed inside its signature window must not bring back a deleted
/// envelope.
#[tokio::test]
async fn replayed_put_cannot_resurrect_a_deleted_envelope() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let body = sealed(&mesh, b"read once")?;
    let nonce = h.solve(&mesh)?;
    let scope = put_scope(&body);
    let request = |h: &Harness| -> Result<RequestBuilder, Box<dyn std::error::Error>> {
        Ok(h.signed(h.http.put(h.url(&mesh, None)), &mesh, &scope)?
            .header(HEADER_BODY_HASH, hex::encode(scope.subject))
            .header(HEADER_POW, nonce.to_string())
            .body(body.clone()))
    };
    let captured = request(&h)?;
    assert_eq!(request(&h)?.send().await?.status(), StatusCode::CREATED);
    let id = scope.subject;
    let resp = h
        .signed(
            h.http.delete(h.url(&mesh, Some(&hex::encode(id)))),
            &mesh,
            &id_scope(SpoolMethod::Delete, id),
        )?
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    h.now.fetch_add(30, Ordering::SeqCst);
    let replay = captured.send().await?;
    assert_eq!(replay.status(), StatusCode::GONE);
    assert!(h.list(&mesh).await?.is_empty());
    Ok(())
}

/// Expiry counts from the signed timestamp, so replaying a short-TTL upload after it lapsed
/// cannot mint it a fresh lifetime.
#[tokio::test]
async fn replayed_short_ttl_put_cannot_extend_its_life() -> TestResult {
    let (h, _dir) = harness(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let body = sealed(&mesh, b"one minute")?;
    let scope = RequestScope {
        ttl_secs: 60,
        ..put_scope(&body)
    };
    let nonce = h.solve(&mesh)?;
    let make = || -> Result<RequestBuilder, Box<dyn std::error::Error>> {
        Ok(h.signed(h.http.put(h.url(&mesh, None)), &mesh, &scope)?
            .header(HEADER_BODY_HASH, hex::encode(scope.subject))
            .header(HEADER_TTL, "60")
            .header(HEADER_POW, nonce.to_string())
            .body(body.clone()))
    };
    let captured = make()?;
    assert_eq!(make()?.send().await?.status(), StatusCode::CREATED);
    h.now.fetch_add(100, Ordering::SeqCst);
    let replay = captured.send().await?;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    let err: Value = replay.json().await?;
    assert_eq!(err["error"], "already_expired");
    Ok(())
}

/// Trickling bytes no longer holds an upload slot for minutes: the connection is cut once it
/// falls behind the minimum transfer rate after the grace period.
#[tokio::test]
async fn trickled_upload_is_cut_off_after_the_grace_period() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // The production grace is 15 s; a short one exercises the same rule in about a second. The
    // rule is checked once per PROGRESS_TICK and counts whole seconds past the grace, so the cut
    // lands on the third tick (1.5 s).
    let (h, _dir) = harness_with_grace(LIMITS, std::time::Duration::from_millis(300)).await?;
    let mesh = MeshSecret::generate()?;
    let body = sealed(&mesh, b"slow")?;
    let scope = put_scope(&body);
    let auth = sign_request(&mesh.mailbox_signing_key(), &scope, h.now())?;
    let addr = h.base.trim_start_matches("http://");
    let mut sock = tokio::net::TcpStream::connect(addr).await?;
    let head = format!(
        "PUT /v1/mailbox/{} HTTP/1.1\r\nHost: {addr}\r\n{HEADER_PUBKEY}: {}\r\n{HEADER_TIMESTAMP}: {}\r\n\
         {HEADER_SIGNATURE}: {}\r\n{HEADER_POW}: {}\r\n{HEADER_BODY_HASH}: {}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        mesh.mailbox_id().to_hex(),
        auth.pubkey_hex(),
        auth.timestamp_secs,
        auth.signature_hex(),
        h.solve(&mesh)?,
        hex::encode(scope.subject),
        body.len(),
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(&body[..10]).await?;
    let started = std::time::Instant::now();
    let mut response = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        sock.read_to_string(&mut response),
    )
    .await??;
    assert!(response.starts_with("HTTP/1.1 408"), "{response}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    Ok(())
}

#[test]
fn proof_of_work_rises_as_the_spool_fills() {
    use scrip_spool_server::http::pow_difficulty_for;
    assert_eq!(pow_difficulty_for(20, 0.0), 20);
    assert_eq!(pow_difficulty_for(20, 0.5), 20);
    assert_eq!(pow_difficulty_for(20, 0.75), 24);
    assert_eq!(pow_difficulty_for(20, 1.0), 28);
    assert_eq!(
        pow_difficulty_for(20, 5.0),
        28,
        "never above what clients will grind"
    );
}

// ---- CORS (guest rooms run in a browser on another origin) ---------------------------------

const GUEST_ORIGIN: &str = "https://guest.example";

async fn cors_harness(
    cors: CorsOrigins,
) -> Result<(Harness, tempfile::TempDir), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let h = Harness::start_with_cors(
        dir.path(),
        LIMITS,
        Arc::new(AtomicU64::new(START)),
        &cors,
        UPLOAD_GRACE,
    )
    .await?;
    Ok((h, dir))
}

fn allow_origin(resp: &Response) -> Option<String> {
    resp.headers()
        .get("access-control-allow-origin")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn header_list(resp: &Response, name: &str) -> String {
    resp.headers()
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(",")
        .to_ascii_lowercase()
}

async fn preflight(
    h: &Harness,
    origin: &str,
    method: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    let mesh = MeshSecret::from_bytes([3; 32]);
    Ok(h.http
        .request(
            reqwest::Method::OPTIONS,
            h.url(&mesh, Some(&"ab".repeat(32))),
        )
        .header("origin", origin)
        .header("access-control-request-method", method)
        .header(
            "access-control-request-headers",
            "content-type,x-scrip-pubkey,x-scrip-timestamp,x-scrip-sig,x-scrip-body-hash,\
             x-scrip-pow,x-scrip-ttl",
        )
        .send()
        .await?)
}

/// A configured origin gets CORS headers on replies (errors too, so a page can read why), and
/// its preflights for signed PUT/DELETE with the custom headers are answered.
#[tokio::test]
async fn cors_allows_configured_origins_including_preflight() -> TestResult {
    let (h, _dir) = cors_harness(CorsOrigins::parse(GUEST_ORIGIN)?).await?;
    let mesh = MeshSecret::generate()?;

    let resp = h
        .signed(h.http.get(h.url(&mesh, None)), &mesh, &list_scope())?
        .header("origin", GUEST_ORIGIN)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(allow_origin(&resp).as_deref(), Some(GUEST_ORIGIN));
    assert!(header_list(&resp, "vary").contains("origin"));
    assert!(
        resp.headers()
            .get("access-control-allow-credentials")
            .is_none()
    );

    let unsigned = h
        .http
        .get(h.url(&mesh, None))
        .header("origin", GUEST_ORIGIN)
        .send()
        .await?;
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(allow_origin(&unsigned).as_deref(), Some(GUEST_ORIGIN));

    for method in ["PUT", "DELETE", "GET"] {
        let resp = preflight(&h, GUEST_ORIGIN, method).await?;
        assert!(resp.status().is_success(), "{method}: {}", resp.status());
        assert_eq!(allow_origin(&resp).as_deref(), Some(GUEST_ORIGIN));
        let methods = header_list(&resp, "access-control-allow-methods");
        assert!(methods.contains(&method.to_ascii_lowercase()), "{methods}");
        let headers = header_list(&resp, "access-control-allow-headers");
        for needed in [
            "x-scrip-pubkey",
            "x-scrip-timestamp",
            "x-scrip-sig",
            "x-scrip-body-hash",
            "x-scrip-pow",
            "x-scrip-ttl",
            "content-type",
        ] {
            assert!(headers.contains(needed), "{needed} missing from {headers}");
        }
        assert_eq!(header_list(&resp, "access-control-max-age"), "600");
    }

    // A browser upload end to end: CORS headers on the PoW demand and on the stored reply.
    let envelope = sealed(&mesh, b"from a browser")?;
    let scope = put_scope(&envelope);
    let send = |pow: Option<u64>| -> Result<_, Box<dyn std::error::Error>> {
        let mut req = h
            .signed(h.http.put(h.url(&mesh, None)), &mesh, &scope)?
            .header(HEADER_BODY_HASH, hex::encode(scope.subject))
            .header("origin", GUEST_ORIGIN);
        if let Some(n) = pow {
            req = req.header(HEADER_POW, n.to_string());
        }
        Ok(req.body(envelope.clone()).send())
    };
    let demanded = send(None)?.await?;
    assert_eq!(demanded.status(), StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(allow_origin(&demanded).as_deref(), Some(GUEST_ORIGIN));
    let stored = send(Some(h.solve(&mesh)?))?.await?;
    assert_eq!(stored.status(), StatusCode::CREATED);
    assert_eq!(allow_origin(&stored).as_deref(), Some(GUEST_ORIGIN));
    Ok(())
}

/// Other origins get no CORS headers (so browsers keep the reply from their pages), and with
/// CORS off nobody does; the API itself still answers non-browser clients.
#[tokio::test]
async fn cors_refuses_other_origins_and_is_off_by_default() -> TestResult {
    let mesh = MeshSecret::generate()?;
    for (cors, origin) in [
        (CorsOrigins::parse(GUEST_ORIGIN)?, "https://evil.example"),
        (
            CorsOrigins::parse(GUEST_ORIGIN)?,
            "https://guest.example.evil.example",
        ),
        (CorsOrigins::parse(GUEST_ORIGIN)?, "null"),
        (CorsOrigins::Disabled, GUEST_ORIGIN),
    ] {
        let (h, _dir) = cors_harness(cors.clone()).await?;
        let resp = h
            .signed(h.http.get(h.url(&mesh, None)), &mesh, &list_scope())?
            .header("origin", origin)
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(allow_origin(&resp), None, "{cors:?} {origin}");
        let pre = preflight(&h, origin, "PUT").await?;
        assert_eq!(allow_origin(&pre), None, "{cors:?} {origin}");
    }
    Ok(())
}

#[tokio::test]
async fn cors_any_origin_answers_with_a_wildcard() -> TestResult {
    let (h, _dir) = cors_harness(CorsOrigins::Any).await?;
    let resp = preflight(&h, "https://anyone.example", "DELETE").await?;
    assert!(resp.status().is_success());
    assert_eq!(allow_origin(&resp).as_deref(), Some("*"));
    let health = h
        .http
        .get(format!("{}/healthz", h.base))
        .header("origin", "https://anyone.example")
        .send()
        .await?;
    assert_eq!(allow_origin(&health).as_deref(), Some("*"));
    Ok(())
}
