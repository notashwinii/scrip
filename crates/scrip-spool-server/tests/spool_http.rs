//! End-to-end Blind Spool tests over a real loopback TCP socket.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use reqwest::{Client, RequestBuilder, StatusCode};
use scrip_proto::envelope::{open, seal};
use scrip_proto::spool_auth::{
    HEADER_PUBKEY, HEADER_SIGNATURE, HEADER_TIMESTAMP, SpoolMethod, sign_request,
};
use scrip_proto::{MeshSecret, pow};
use scrip_spool_server::http::{HEADER_POW, HEADER_TTL, MAX_TTL_SECS};
use scrip_spool_server::{AppState, Store, StoreLimits, router};
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const START: u64 = 1_800_000_000;
const DIFFICULTY: u32 = 8;

struct Harness {
    base: String,
    now: Arc<AtomicU64>,
    http: Client,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn start(limits: StoreLimits) -> Result<Self, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let now = Arc::new(AtomicU64::new(START));
        let clock_now = now.clone();
        let store = Arc::new(Store::open(dir.path(), limits, START).await?);
        let app = router(AppState {
            store,
            pow_difficulty: DIFFICULTY,
            clock: Arc::new(move || clock_now.load(Ordering::SeqCst)),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self {
            base,
            now,
            http: Client::new(),
            _dir: dir,
        })
    }

    fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }

    fn url(&self, mesh: &MeshSecret, id: Option<&str>) -> String {
        let mb = mesh.mailbox_id().to_hex();
        id.map_or_else(
            || format!("{}/v1/mailbox/{mb}", self.base),
            |id| format!("{}/v1/mailbox/{mb}/{id}", self.base),
        )
    }

    fn signed(
        &self,
        req: RequestBuilder,
        mesh: &MeshSecret,
        method: SpoolMethod,
        subject: &[u8; 32],
    ) -> RequestBuilder {
        let auth = sign_request(&mesh.mailbox_signing_key(), method, subject, self.now());
        req.header(HEADER_PUBKEY, auth.pubkey_hex())
            .header(HEADER_TIMESTAMP, auth.timestamp_secs.to_string())
            .header(HEADER_SIGNATURE, auth.signature_hex())
    }

    async fn put(
        &self,
        mesh: &MeshSecret,
        body: Vec<u8>,
        pow_nonce: Option<u64>,
    ) -> reqwest::Result<reqwest::Response> {
        let hash = *blake3::hash(&body).as_bytes();
        let mut req = self.signed(
            self.http.put(self.url(mesh, None)),
            mesh,
            SpoolMethod::Put,
            &hash,
        );
        if let Some(n) = pow_nonce {
            req = req.header(HEADER_POW, n.to_string());
        }
        req.body(body).send().await
    }

    async fn list(&self, mesh: &MeshSecret) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        let resp = self
            .signed(
                self.http.get(self.url(mesh, None)),
                mesh,
                SpoolMethod::List,
                &[0; 32],
            )
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        Ok(resp.json().await?)
    }
}

const LIMITS: StoreLimits = StoreLimits {
    max_mailbox_bytes: 200 * 1024 * 1024,
    max_total_bytes: 1024 * 1024 * 1024,
};

fn id_bytes(hex_id: &str) -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex_id, &mut out)?;
    Ok(out)
}

/// Sender drops while the receiver is asleep; receiver later drains, decrypts and purges.
#[tokio::test]
async fn async_handoff_put_list_get_delete() -> TestResult {
    let h = Harness::start(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let mailbox = mesh.mailbox_id();
    let envelope = seal(
        &mesh.envelope_key(),
        &mailbox,
        b"clipboard: hello from laptop",
    )?;

    // First contact needs proof of work.
    let resp = h.put(&mesh, envelope.clone(), None).await?;
    assert_eq!(resp.status(), StatusCode::PRECONDITION_REQUIRED);
    let body: Value = resp.json().await?;
    assert_eq!(body["pow_difficulty"], DIFFICULTY);

    let resp = h
        .put(
            &mesh,
            envelope.clone(),
            Some(pow::solve(&mailbox, DIFFICULTY)),
        )
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);

    // Mailbox now known: no further PoW, and identical re-upload is idempotent.
    assert_eq!(
        h.put(&mesh, envelope.clone(), None).await?.status(),
        StatusCode::CREATED
    );

    // A second device holding the same mesh secret drains the mailbox.
    let phone = MeshSecret::from_bytes(*mesh.as_bytes());
    let listed = h.list(&phone).await?;
    assert_eq!(listed.len(), 1);
    let id_hex = listed[0]["id"].as_str().ok_or("missing id")?.to_owned();
    let id = id_bytes(&id_hex)?;

    let resp = h
        .signed(
            h.http.get(h.url(&phone, Some(&id_hex))),
            &phone,
            SpoolMethod::Get,
            &id,
        )
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let fetched = resp.bytes().await?;
    assert_eq!(
        open(&phone.envelope_key(), &mailbox, &fetched)?,
        b"clipboard: hello from laptop"
    );

    let resp = h
        .signed(
            h.http.delete(h.url(&phone, Some(&id_hex))),
            &phone,
            SpoolMethod::Delete,
            &id,
        )
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(h.list(&phone).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn rejects_unsigned_forged_and_replayed_requests() -> TestResult {
    let h = Harness::start(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let attacker = MeshSecret::generate()?;

    // No auth headers at all.
    let resp = h.http.get(h.url(&mesh, None)).send().await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Attacker signs with their own key against the victim's mailbox.
    let auth = sign_request(
        &attacker.mailbox_signing_key(),
        SpoolMethod::List,
        &[0; 32],
        h.now(),
    );
    let resp = h
        .http
        .get(h.url(&mesh, None))
        .header(HEADER_PUBKEY, auth.pubkey_hex())
        .header(HEADER_TIMESTAMP, auth.timestamp_secs.to_string())
        .header(HEADER_SIGNATURE, auth.signature_hex())
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // A valid request captured and replayed after the window closes.
    let req = h.signed(
        h.http.get(h.url(&mesh, None)),
        &mesh,
        SpoolMethod::List,
        &[0; 32],
    );
    h.now.fetch_add(121, Ordering::SeqCst);
    assert_eq!(req.send().await?.status(), StatusCode::UNAUTHORIZED);

    // Body swapped after signing.
    let mailbox = mesh.mailbox_id();
    let hash = *blake3::hash(b"signed body").as_bytes();
    let resp = h
        .signed(
            h.http.put(h.url(&mesh, None)),
            &mesh,
            SpoolMethod::Put,
            &hash,
        )
        .header(HEADER_POW, pow::solve(&mailbox, DIFFICULTY).to_string())
        .body(b"different body".to_vec())
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn ttl_is_clamped_and_expired_envelopes_disappear() -> TestResult {
    let h = Harness::start(LIMITS).await?;
    let mesh = MeshSecret::generate()?;
    let nonce = pow::solve(&mesh.mailbox_id(), DIFFICULTY);

    // Guest-room style 1h TTL, plus an absurd TTL that must clamp to 48h.
    let hash_short = *blake3::hash(b"guest").as_bytes();
    let resp = h
        .signed(
            h.http.put(h.url(&mesh, None)),
            &mesh,
            SpoolMethod::Put,
            &hash_short,
        )
        .header(HEADER_POW, nonce.to_string())
        .header(HEADER_TTL, "3600")
        .body(b"guest".to_vec())
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let hash_long = *blake3::hash(b"mesh").as_bytes();
    let resp = h
        .signed(
            h.http.put(h.url(&mesh, None)),
            &mesh,
            SpoolMethod::Put,
            &hash_long,
        )
        .header(HEADER_TTL, "99999999")
        .body(b"mesh".to_vec())
        .send()
        .await?;
    let meta: Value = resp.json().await?;
    assert_eq!(meta["expires_at"], START + MAX_TTL_SECS);

    h.now.fetch_add(3600, Ordering::SeqCst);
    assert_eq!(h.list(&mesh).await?.len(), 1);
    h.now.store(START + MAX_TTL_SECS, Ordering::SeqCst);
    assert!(h.list(&mesh).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn mailbox_quota_and_bad_input() -> TestResult {
    let h = Harness::start(StoreLimits {
        max_mailbox_bytes: 10_000,
        max_total_bytes: 1_000_000,
    })
    .await?;
    let mesh = MeshSecret::generate()?;
    let nonce = pow::solve(&mesh.mailbox_id(), DIFFICULTY);
    assert_eq!(
        h.put(&mesh, vec![1; 6000], Some(nonce)).await?.status(),
        StatusCode::CREATED
    );
    assert_eq!(
        h.put(&mesh, vec![2; 6000], None).await?.status(),
        StatusCode::INSUFFICIENT_STORAGE
    );
    assert_eq!(
        h.put(&mesh, Vec::new(), None).await?.status(),
        StatusCode::BAD_REQUEST
    );

    let resp = h
        .http
        .get(format!("{}/v1/mailbox/not-hex", h.base))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = h.http.get(format!("{}/healthz", h.base)).send().await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(())
}
