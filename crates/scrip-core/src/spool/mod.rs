//! Asynchronous delivery through the Blind Spool: a device drops what its mesh has not seen
//! into the mesh's spool mailbox, and members that were asleep or offline drain it later, so
//! two devices converge without ever being online together.
//!
//! **Configuration.** The spool URL is a mesh-wide setting kept in the CRDT (`scrip spool set
//! <URL>` on any member), so every device uses the same mailbox on the same spool. Members are
//! one trust domain, so any of them may change it. Only `https` URLs are accepted, except for
//! loopback hosts, which only the device that set the URL (or one running offline) uses, so a
//! member cannot aim other devices at their own local services. The URL's host (with `:port`
//! when it is not the scheme's default) is the audience bound into every request signature and
//! must equal the server's `SCRIP_SPOOL_AUDIENCE`. A URL never carries a key: the mailbox is
//! derived from the mesh secret.
//!
//! **Keys.** Envelopes are sealed and the mailbox owned with [`scrip_proto::SpoolKeys`] of the
//! mesh's current key epoch ([`crate::Engine::mesh_epoch`]); each epoch has its own envelope
//! key and mailbox. Removing a device rotates the secret and the epoch ([`crate::Engine::
//! remove_device`]), so the removed device's old keys no longer open anything new and remaining
//! devices stop using the old mailbox once they have the new secret. The signed removal record
//! itself (no secret in it) is also dropped into the old mailbox as a notice, persisted and
//! repeated until it expires ([`Spool::announce_due`]), so a member that has not synced since
//! the rotation learns to reject the removed device. This is best effort: the removed device
//! holds the old mailbox's credentials and can delete the notice. Inside, each payload is
//! signed by the sending device's own identity key ([`scrip_proto::spool_payload`]), and a
//! receiver applies nothing unless the signer is a current member of its signed ledger, so a
//! holder of the mesh secret who is not a member (an ex-member) cannot get changes applied.
//! Such a holder can still read, delete and flood the *old* mailbox until its drops expire
//! (48 h).
//!
//! **Outbox** ([`Spool::push`]). One push uploads, in at most [`MAX_ENVELOPES_PER_PUSH`]
//! envelopes, the CRDT updates since what this device last uploaded (its whole state with the
//! first change after [`crate::engine::SPOOL_FULL_REFRESH_SECS`], so a reader whose earlier
//! envelopes expired can catch up), burned ids not uploaded yet, content records of visible
//! items not uploaded yet, and the bytes of files up to [`crate::engine::SPOOL_MAX_BLOB`] (at
//! most [`MAX_BLOB_BYTES_PER_PUSH`] per push; larger files stay peer to peer). What reached the
//! spool is recorded per part, so a failed push resumes where it stopped. Content goes only for
//! items whose metadata a reader can have (covered by an earlier upload or by this push's
//! updates). The first upload to a fresh mailbox solves the spool's proof of work off the async
//! runtime, once per mailbox and PoW epoch (the nonce is cached). A full mailbox or spool, or a
//! busy one, makes pushes back off for a while. A push that reuses an outbox computed before a
//! sync round first rechecks it: content and burns the round changed are never sealed.
//!
//! **Inbox** ([`Spool::drain`]). Lists the mailbox, downloads envelopes not yet processed
//! (oldest first, at most [`MAX_DRAIN_ENVELOPES`], [`MAX_DRAIN_BYTES`] and [`DRAIN_DEADLINE`]
//! per drain), checks each one's hash, opens it, verifies the signature and the signer's
//! membership, then applies it (full refreshes first) through the same engine paths as
//! peer-to-peer sync (CRDT import, burns by value, content that must open its item's
//! commitment, file bytes that must match the item's hash). An envelope counts as processed only
//! once all of it is stored; one that needs history or item metadata this device lacks is kept
//! aside (outside the drain's bounds) and retried when something new applies, one that is refused
//! leaves nothing of itself in the document or on disk, and one that fails (a bad download, a
//! full disk) is retried after a backoff without blocking the rest.
//! Processed ids are remembered until a replay would be older than the spool's 48 h lifetime
//! plus [`REPLAY_SLACK_SECS`], and older payloads are refused, so a replay is never re-applied
//! (and applying is idempotent anyway).
//!
//! **Deletion.** All members share one mailbox, so no reader can delete what it consumed, and
//! this client never deletes: envelopes expire after 48 h. Copies of content burned meanwhile
//! stay on the spool, encrypted, until they expire (the spool operator never has the key, but
//! can delete or withhold envelopes; delivery through the spool is best effort).

pub mod http;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use bytes::Bytes;
use scrip_proto::envelope::{open, seal};
use scrip_proto::frames::ContentWire;
use scrip_proto::spool_payload::{
    BlobWire, MAX_BODY_BLOBS, MAX_BODY_LEN, MAX_BODY_RECORDS, SpoolBody, open_payload, sign_payload,
};
use scrip_proto::{MailboxId, MeshSecret, SpoolKeys, pow};
use serde::{Deserialize, Serialize};

use crate::blobs::BlobStore;
use crate::engine::{SpoolEnvelope, SpoolEnvelopeOutcome, Uploaded, now_ms};
use crate::error::{CoreError, Result};
use crate::model::{BlobRef, ContentRecord};
use crate::net::{SharedEngine, with_engine};
pub use http::{Fetched, Listed, PutOutcome, Refusal, SpoolHttp};

/// How long the spool keeps an envelope (its hard maximum).
pub const ENVELOPE_TTL_SECS: u64 = 48 * 60 * 60;
/// Clock difference tolerated between devices when judging a payload's age.
pub const REPLAY_SLACK_SECS: u64 = 10 * 60;
pub const MAX_DRAIN_ENVELOPES: usize = 64;
pub const MAX_DRAIN_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_ENVELOPES_PER_PUSH: usize = 4;
pub const MAX_BLOB_BYTES_PER_PUSH: u64 = 8 * 1024 * 1024;
/// Room left in each body for encoding overhead the size estimates do not count.
const BODY_MARGIN: usize = 1024 * 1024;
/// Pushes pause this long after the spool reported being full, busy, or refused a request.
const BACKOFF_FULL: Duration = Duration::from_secs(10 * 60);
const BACKOFF_BUSY: Duration = Duration::from_secs(30);
const BACKOFF_REJECTED: Duration = Duration::from_secs(5 * 60);
/// A drain round stops starting new work after this long.
pub const DRAIN_DEADLINE: Duration = Duration::from_secs(120);
/// Memory kept for opened envelopes waiting on history or metadata; beyond it only their ids
/// are kept (and they are fetched again when worth retrying).
pub const MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;
/// A failed entry is retried after this, doubling per failure up to [`FAIL_BACKOFF_MAX`].
const FAIL_BACKOFF_BASE: Duration = Duration::from_secs(30);
const FAIL_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// Longest proof-of-work search before giving up.
const POW_TIMEOUT: Duration = Duration::from_secs(60);

/// A validated spool base URL: `https://host[:port][/path]`, or `http://` for loopback hosts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpoolUrl {
    base: String,
    audience: String,
}

impl SpoolUrl {
    pub fn parse(input: &str) -> Result<Self> {
        let bad = |why: &str| CoreError::Invalid(format!("spool URL {why}"));
        let input = input.trim();
        if input.len() > crate::doc::MAX_SETTING_LEN {
            return Err(bad("is too long"));
        }
        let url = url::Url::parse(input).map_err(|e| bad(&format!("is invalid: {e}")))?;
        let host = url.host().ok_or_else(|| bad("needs a host"))?;
        let loopback = match &host {
            url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
            url::Host::Ipv4(ip) => ip.is_loopback(),
            url::Host::Ipv6(ip) => ip.is_loopback(),
        };
        match url.scheme() {
            "https" => {}
            "http" if loopback => {}
            "http" => return Err(bad("must use https (plain http only for loopback)")),
            _ => return Err(bad("must be an https URL")),
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(bad("must not carry credentials"));
        }
        // Nothing secret ever belongs in it, and a query or fragment would be ambiguous.
        if url.query().is_some() || url.fragment().is_some() {
            return Err(bad("must not have a query or fragment"));
        }
        let host = url.host_str().ok_or_else(|| bad("needs a host"))?;
        // Bind the port too when it is not the scheme's default, so another service on the same
        // host name (or the same host on another port) cannot replay a captured request.
        let audience = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        if audience.is_empty() || audience.len() > 255 {
            return Err(bad("host is too long"));
        }
        let base = url.as_str().trim_end_matches('/').to_owned();
        Ok(Self { base, audience })
    }

    /// The normalized URL (no trailing slash).
    pub fn as_str(&self) -> &str {
        &self.base
    }

    /// Whether this is a plain-http (loopback) URL, which only the device that set it, or one
    /// running offline, may use.
    pub fn is_plain_http(&self) -> bool {
        self.base.starts_with("http://")
    }

    /// The host, plus `:port` when the URL uses a non-default port, bound into request
    /// signatures.
    pub fn audience(&self) -> &str {
        &self.audience
    }

    fn mailbox(&self, mailbox: &MailboxId, id: Option<&str>) -> String {
        match id {
            Some(id) => format!("{}/v1/mailbox/{}/{id}", self.base, mailbox.to_hex()),
            None => format!("{}/v1/mailbox/{}", self.base, mailbox.to_hex()),
        }
    }

    /// Identifies an outbox: what was uploaded to one spool and epoch says nothing about another.
    fn target(&self, epoch: u64) -> String {
        format!("{} epoch={epoch}", self.base)
    }
}

/// What one push did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushReport {
    /// Envelopes newly stored.
    pub envelopes: usize,
    /// Envelopes the spool answered `410` for: deleted after an earlier identical upload, so
    /// already delivered.
    pub already_delivered: usize,
    pub bytes: u64,
    pub content: usize,
    pub burns: usize,
    pub blobs: usize,
    /// Whether this push had to solve the spool's proof of work.
    pub pow: bool,
    /// Proof-of-work searches run during this push (a cached nonce is reused).
    pub pow_solves: usize,
    /// A full refresh was due but too large; only changes were sent.
    pub full_refresh_skipped: bool,
    /// Whether something is still waiting (more than one push carries, or a refusal).
    pub remaining: bool,
}

/// What one drain did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainReport {
    /// Envelopes in the mailbox.
    pub listed: usize,
    pub fetched: usize,
    /// Envelopes from members applied (whether or not they changed anything).
    pub applied: usize,
    /// This device's own envelopes (skipped).
    pub own: usize,
    /// Envelopes refused in this drain: unreadable, badly signed, stale, or malformed.
    pub rejected: usize,
    /// Envelopes found in this drain to be signed by a device that is not a member (kept in
    /// memory and re-checked when membership changes).
    pub not_member: usize,
    /// Envelopes skipped because they were already refused as a non-member's and membership
    /// has not changed.
    pub not_member_cached: usize,
    /// Envelopes waiting for metadata or history this device lacks (retried once something new
    /// applies, without being downloaded again).
    pub pending: usize,
    /// Entries that failed in this drain (download or local storage), retried after a backoff.
    pub failed: usize,
    pub crdt_changed: bool,
    pub content_received: usize,
    pub burns_received: usize,
    pub blobs_received: usize,
    /// Whether more envelopes are waiting than this drain's bounds allowed.
    pub more: bool,
}

/// How one envelope fared.
enum Outcome {
    Applied {
        changed: bool,
        content: usize,
        burns: usize,
        blobs: usize,
    },
    Own,
    Rejected(String),
    NotMember,
    /// Failed locally (e.g. storing file bytes); nothing is recorded.
    Failed(String),
}

/// A solved proof of work, valid for one mailbox for one PoW epoch.
#[derive(Clone, Copy, Debug)]
struct PowCache {
    mailbox: MailboxId,
    epoch: u64,
    bits: u32,
    nonce: u64,
    /// Already re-solved once at a higher difficulty in this epoch.
    escalated: bool,
}

#[derive(Default)]
struct State {
    backoff_until: Option<Instant>,
    pow: Option<PowCache>,
    pow_solves: usize,
    /// Envelopes from non-members, with the member set digest when they were refused.
    not_member: HashMap<[u8; 32], [u8; 32]>,
    /// Envelopes waiting for history or metadata: opened bodies while within
    /// [`MAX_PENDING_BYTES`], else just the id (fetched again when worth retrying).
    pending: HashMap<[u8; 32], Option<std::sync::Arc<Opened>>>,
    pending_bytes: usize,
    /// The document version when pending envelopes were last retried.
    pending_vv: Vec<u8>,
    /// Entries that failed: retry not before the instant; consecutive failures.
    failed: HashMap<[u8; 32], (Instant, u32)>,
    /// Makes storing file bytes fail (tests).
    fail_blobs: bool,
}

impl State {
    fn note_failure(&mut self, id: [u8; 32]) {
        let attempts = self.failed.get(&id).map_or(0, |(_, n)| *n);
        let wait = FAIL_BACKOFF_BASE
            .saturating_mul(1 << attempts.min(6))
            .min(FAIL_BACKOFF_MAX);
        self.failed
            .insert(id, (Instant::now() + wait, attempts.saturating_add(1)));
    }

    fn forget_pending(&mut self, id: &[u8; 32]) {
        if let Some(Some(opened)) = self.pending.remove(id) {
            self.pending_bytes = self.pending_bytes.saturating_sub(opened.weight);
        }
    }

    fn keep_pending(&mut self, opened: Opened) {
        self.keep_pending_arc(std::sync::Arc::new(opened));
    }

    fn keep_pending_arc(&mut self, opened: std::sync::Arc<Opened>) {
        let id = opened.id;
        self.forget_pending(&id);
        if self.pending_bytes.saturating_add(opened.weight) <= MAX_PENDING_BYTES {
            self.pending_bytes += opened.weight;
            self.pending.insert(id, Some(opened));
        } else {
            self.pending.insert(id, None);
        }
    }
}

/// A mesh's spool client (one per spool URL).
pub struct Spool {
    http: SpoolHttp,
    state: std::sync::Mutex<State>,
}

impl std::fmt::Debug for Spool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spool")
            .field("url", &self.http.url().as_str())
            .finish_non_exhaustive()
    }
}

/// The identity and keys a push or drain works with.
struct Identity {
    keys: SpoolKeys,
    device: iroh::SecretKey,
    own: [u8; 32],
}

async fn identity(engine: &SharedEngine) -> Result<Identity> {
    with_engine(engine, identity_of).await
}

/// This device's spool identity, read from the engine in the caller's own engine call.
fn identity_of(e: &mut crate::engine::Engine) -> Result<Identity> {
    let mesh = e.mesh_secret()?;
    let epoch = e.mesh_epoch();
    let node = zeroize::Zeroizing::new(e.node_secret()?);
    let device = iroh::SecretKey::from_bytes(&node);
    Ok(Identity {
        keys: MeshSecret::spool_keys(&mesh, epoch),
        own: *device.public().as_bytes(),
        device,
    })
}

fn now_secs() -> u64 {
    http::now_secs()
}

fn as_i64(secs: u64) -> i64 {
    i64::try_from(secs).unwrap_or(i64::MAX)
}

/// One item's share of a push: its content record (re-sent alongside its file's bytes so they
/// always arrive together) and maybe those bytes.
struct Unit {
    id: String,
    record: ContentRecord,
    send_content: bool,
    blob: Option<Vec<u8>>,
}

/// A body ready to upload and what it carries.
struct Planned {
    body: SpoolBody,
    has_updates: bool,
    burned: Vec<String>,
    content: Vec<String>,
    blobs: Vec<String>,
}

fn wire_size(w: &ContentWire) -> usize {
    w.item_id.len() + w.salt.len() + w.body.len() + 16
}

fn empty_plan() -> Planned {
    Planned {
        body: SpoolBody::default(),
        has_updates: false,
        burned: Vec::new(),
        content: Vec::new(),
        blobs: Vec::new(),
    }
}

/// Packs the outbox into at most [`MAX_ENVELOPES_PER_PUSH`] bodies; returns them and whether
/// anything was left for a later push.
///
/// Content goes only for items a reader can know: those `covered` by earlier uploads, or any
/// item when this push carries the updates. So when the updates are too large for the spool,
/// content of items they introduce waits too (a reader would otherwise get records it cannot
/// place).
fn plan(
    updates: Vec<u8>,
    full: bool,
    burned: Vec<String>,
    units: Vec<Unit>,
    covered: &HashSet<String>,
) -> (Vec<Planned>, bool) {
    let limit = MAX_BODY_LEN - BODY_MARGIN;
    let mut left_over = false;
    // Updates too large for an envelope stay peer to peer (the version is not advanced, so they
    // are offered again, e.g. folded into a smaller full refresh).
    let updates = if updates.len() > limit / 2 {
        tracing::warn!(
            len = updates.len(),
            "CRDT updates too large for the spool; they travel peer to peer only"
        );
        left_over = true;
        Vec::new()
    } else {
        updates
    };
    let has_updates = !updates.is_empty();
    let mut used = updates.len();
    let mut burned = burned;
    if burned.len() > MAX_BODY_RECORDS {
        burned.truncate(MAX_BODY_RECORDS);
        left_over = true;
    }
    used += burned.len() * 40;
    let mut current = Planned {
        body: SpoolBody {
            updates,
            full: full && has_updates,
            burned: burned.clone(),
            removals: Vec::new(),
            ..SpoolBody::default()
        },
        has_updates,
        burned,
        content: Vec::new(),
        blobs: Vec::new(),
    };
    let mut done = Vec::new();
    for unit in units {
        if !has_updates && !covered.contains(&unit.id) {
            left_over = true;
            continue;
        }
        let Some(wire) = crate::net::content_wire(&unit.id, &unit.record) else {
            continue;
        };
        let size = wire_size(&wire) + unit.blob.as_ref().map_or(0, |b| b.len() + 48);
        let full = current.body.content.len() >= MAX_BODY_RECORDS
            || (unit.blob.is_some() && current.body.blobs.len() >= MAX_BODY_BLOBS)
            || used + size > limit;
        if full {
            if done.len() + 1 >= MAX_ENVELOPES_PER_PUSH || size > limit {
                left_over = true;
                continue;
            }
            done.push(std::mem::replace(&mut current, empty_plan()));
            used = 0;
        }
        used += size;
        current.body.content.push(wire);
        if unit.send_content {
            current.content.push(unit.id.clone());
        }
        if let Some(bytes) = unit.blob {
            current.blobs.push(unit.id.clone());
            current.body.blobs.push(BlobWire {
                item_id: unit.id,
                bytes,
            });
        }
    }
    if !current.body.is_empty() {
        done.push(current);
    }
    (done, left_over)
}

/// A downloaded envelope, opened and verified, ready to apply (and to keep while pending).
struct Opened {
    id: [u8; 32],
    expires_at: u64,
    created: u64,
    /// Sending device (hex); re-checked against `devices` whenever the body is applied.
    sender: String,
    body: SpoolBody,
    /// Rough memory held by `body`.
    weight: usize,
}

/// Digest of the member set, so a refused non-member is re-checked when membership changes.
fn members_digest(devices: &[crate::doc::Device]) -> [u8; 32] {
    let mut ids: Vec<&str> = devices.iter().map(|d| d.node_id.as_str()).collect();
    ids.sort_unstable();
    let mut h = blake3::Hasher::new();
    for id in ids {
        h.update(id.as_bytes());
        h.update(b"\n");
    }
    *h.finalize().as_bytes()
}

impl Spool {
    pub fn new(url: SpoolUrl) -> Result<Self> {
        Ok(Self {
            http: SpoolHttp::new(url)?,
            state: std::sync::Mutex::default(),
        })
    }

    pub fn url(&self) -> &SpoolUrl {
        self.http.url()
    }

    /// The raw HTTP client (diagnostics and tests).
    pub fn http(&self) -> &SpoolHttp {
        &self.http
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes storing file bytes from the spool fail, as a full disk would. Test-only.
    #[doc(hidden)]
    pub fn fail_blob_storage_for_test(&self, fail: bool) {
        self.state().fail_blobs = fail;
    }

    /// Forgets failure backoffs, so failed entries are retried at once. Test-only.
    #[doc(hidden)]
    pub fn clear_failures_for_test(&self) {
        self.state().failed.clear();
    }

    fn back_off(&self, refusal: &Refusal) -> CoreError {
        let (wait, why) = match refusal {
            Refusal::Full(m) => (BACKOFF_FULL, m),
            Refusal::Busy(m) => (BACKOFF_BUSY, m),
            Refusal::Rejected(m) => (BACKOFF_REJECTED, m),
        };
        self.state().backoff_until = Some(Instant::now() + wait);
        CoreError::Spool(format!("{why}; retrying in {} s", wait.as_secs()))
    }

    /// The spool keys this mesh uses now (tests craft envelopes with them).
    pub async fn keys(engine: &SharedEngine) -> Result<SpoolKeys> {
        Ok(identity(engine).await?.keys)
    }

    /// Uploads one sealed envelope (see [`Spool::upload`]); for tools and tests that craft
    /// their own envelopes.
    pub async fn put_envelope(&self, keys: &SpoolKeys, sealed: Bytes) -> Result<PutOutcome> {
        self.put_envelope_with_ttl(keys, sealed, 0).await
    }

    /// [`Spool::put_envelope`] asking the spool to keep the envelope for `ttl_secs` (0 asks for
    /// the spool's default lifetime; it clamps the value to its own range).
    pub async fn put_envelope_with_ttl(
        &self,
        keys: &SpoolKeys,
        sealed: Bytes,
        ttl_secs: u64,
    ) -> Result<PutOutcome> {
        self.upload(keys, sealed, ttl_secs, &mut PushReport::default())
            .await
    }

    /// How many proof-of-work searches this client has run (diagnostics and tests).
    pub fn pow_solves(&self) -> usize {
        self.state().pow_solves
    }

    /// Uploads one sealed envelope, solving the spool's proof of work when it asks. A solved
    /// nonce is cached per mailbox and PoW epoch and reused for every later upload in that
    /// epoch; a higher difficulty is re-solved at most once per epoch. Each attempt is signed
    /// with a fresh timestamp, so solving never makes the signature stale.
    async fn upload(
        &self,
        keys: &SpoolKeys,
        sealed: Bytes,
        ttl_secs: u64,
        report: &mut PushReport,
    ) -> Result<PutOutcome> {
        let mailbox = keys.mailbox_id;
        let mut solves = 0;
        loop {
            let timestamp = now_secs();
            let epoch = pow::epoch_of(timestamp);
            let cached = self
                .state()
                .pow
                .filter(|c| c.mailbox == mailbox && c.epoch == epoch);
            let bits = match self
                .http
                .put_with_ttl(
                    keys,
                    sealed.clone(),
                    timestamp,
                    cached.map(|c| c.nonce),
                    ttl_secs,
                )
                .await?
            {
                PutOutcome::PowRequired(bits) => bits,
                other => return Ok(other),
            };
            if bits > pow::MAX_CLIENT_DIFFICULTY {
                return Err(self.back_off(&Refusal::Rejected(format!(
                    "proof of work too hard: the spool demands {bits} bits (at most {} are \
                     solved)",
                    pow::MAX_CLIENT_DIFFICULTY
                ))));
            }
            let escalated = match cached {
                // Our nonce was refused at a difficulty it meets: only an epoch boundary could
                // explain that, and one fresh solve settles it.
                Some(c) if c.bits >= bits => c.escalated,
                Some(c) if c.escalated => {
                    return Err(self.back_off(&Refusal::Rejected(format!(
                        "proof of work too hard: the spool raised its demand to {bits} bits \
                         again this epoch"
                    ))));
                }
                Some(_) => true,
                None => false,
            };
            if solves >= 2 {
                return Err(self.back_off(&Refusal::Rejected(
                    "the spool keeps refusing solved proof of work".into(),
                )));
            }
            let epoch = pow::epoch_of(now_secs());
            let search = tokio::task::spawn_blocking(move || pow::solve(&mailbox, epoch, bits));
            let nonce = match tokio::time::timeout(POW_TIMEOUT, search).await {
                Ok(Ok(Some(nonce))) => nonce,
                Ok(Ok(None)) => {
                    return Err(self.back_off(&Refusal::Rejected("proof of work too hard".into())));
                }
                Ok(Err(e)) => return Err(CoreError::Spool(e.to_string())),
                Err(_) => {
                    return Err(self.back_off(&Refusal::Rejected(format!(
                        "proof of work too slow ({bits} bits took over {} s)",
                        POW_TIMEOUT.as_secs()
                    ))));
                }
            };
            solves += 1;
            report.pow = true;
            report.pow_solves += 1;
            let mut state = self.state();
            state.pow_solves += 1;
            state.pow = Some(PowCache {
                mailbox,
                epoch,
                bits,
                nonce,
                escalated,
            });
        }
    }

    /// Drops one old-epoch notice (a signed removal record and the admissions it rests on, no
    /// secret) into the mailbox of the key epoch the record rotated away from, so a member still
    /// on that epoch learns of the removal, and stops trusting the removed device, even when no
    /// remaining member is online to sync with it. Best effort: the removed device holds that
    /// mailbox's credentials too and can delete the drop, so the engine repeats it until it
    /// expires ([`crate::engine::SPOOL_NOTICE_REPEAT_SECS`]).
    pub async fn announce_notice(
        &self,
        engine: &SharedEngine,
        notice: &crate::engine::SpoolNotice,
    ) -> Result<()> {
        let node = with_engine(engine, |e| Ok(zeroize::Zeroizing::new(e.node_secret()?))).await?;
        let body = SpoolBody {
            removals: notice.removals.clone(),
            admissions: notice.admissions.clone(),
            ..SpoolBody::default()
        };
        let encoded = body.encode()?;
        let epoch = notice.mailbox_epoch;
        let keys = MeshSecret::spool_keys(&MeshSecret::from_bytes(notice.secret), epoch);
        let device = iroh::SecretKey::from_bytes(&node);
        let created = now_secs();
        let mailbox = keys.mailbox_id;
        let envelope_key = keys.envelope_key.clone();
        let sealed = tokio::task::spawn_blocking(move || {
            let payload =
                sign_payload(device.as_signing_key(), &mailbox, epoch, created, &encoded)?;
            seal(&envelope_key, &mailbox, &payload)
        })
        .await
        .map_err(|e| CoreError::Spool(e.to_string()))??;
        let mut report = PushReport::default();
        match self
            .upload(&keys, Bytes::from(sealed), 0, &mut report)
            .await?
        {
            PutOutcome::Stored { .. } | PutOutcome::AlreadyDelivered => Ok(()),
            PutOutcome::Refused(refusal) => Err(self.back_off(&refusal)),
            PutOutcome::PowRequired(_) => {
                Err(CoreError::Spool("proof of work was not accepted".into()))
            }
        }
    }

    /// Delivers every due old-epoch notice (persisted by the engine, so they survive restarts)
    /// and records each outcome. Returns how many were delivered.
    pub async fn announce_due(&self, engine: &SharedEngine) -> usize {
        let now = i64::try_from(now_secs()).unwrap_or(i64::MAX);
        let due = match with_engine(engine, move |e| e.due_spool_notices(now)).await {
            Ok(due) => due,
            Err(e) => {
                tracing::warn!(error = %e, "reading old-epoch notices failed");
                return 0;
            }
        };
        let mut delivered = 0;
        for notice in due {
            let ok = match self.announce_notice(engine, &notice).await {
                Ok(()) => true,
                Err(e) => {
                    tracing::info!(error = %e, "an old-epoch notice was not delivered; retrying later");
                    false
                }
            };
            delivered += usize::from(ok);
            let id = notice.record_id.clone();
            if let Err(e) = with_engine(engine, move |e| e.spool_notice_done(&id, ok, now)).await {
                tracing::warn!(error = %e, "recording an old-epoch notice failed");
            }
        }
        delivered
    }

    /// Uploads what the mesh has not seen from this device yet (see the module docs). Returns
    /// at once with an error while backing off after a refusal, and uploads nothing while the
    /// ledger is ahead of the secret this device holds.
    pub async fn push(&self, engine: &SharedEngine, blobs: &BlobStore) -> Result<PushReport> {
        self.check_backoff()?;
        let url = self.url().clone();
        let budget = MAX_ENVELOPES_PER_PUSH * (MAX_BODY_LEN - BODY_MARGIN);
        // One engine call: the check, the key and the outbox all see the same epoch.
        let ready = with_engine(engine, move |e| {
            if !e.spool_upload_allowed() {
                return Ok(None);
            }
            let id = identity_of(e)?;
            let target = url.target(id.keys.epoch);
            let outbox = e.spool_outbox(&target, now_ms(), true, budget)?;
            Ok(Some((id, target, outbox)))
        })
        .await?;
        // The ledger moved past the secret this device holds: nothing new is sealed with a
        // secret a removed device may still hold.
        let Some((id, target, outbox)) = ready else {
            return Ok(PushReport::default());
        };
        self.push_outbox(engine, blobs, id, target, outbox).await
    }

    /// Pushes an outbox that was already computed without a refresh (see [`Spool::pending`]),
    /// rebuilding or upgrading it against the state after the sync round that ran since, instead
    /// of building the whole outbox again.
    pub async fn push_pending(
        &self,
        engine: &SharedEngine,
        blobs: &BlobStore,
        pending: crate::engine::Outbox,
    ) -> Result<PushReport> {
        self.check_backoff()?;
        let url = self.url().clone();
        let budget = MAX_ENVELOPES_PER_PUSH * (MAX_BODY_LEN - BODY_MARGIN);
        let ready = with_engine(engine, move |e| {
            if !e.spool_upload_allowed() {
                return Ok(None);
            }
            let id = identity_of(e)?;
            let target = url.target(id.keys.epoch);
            let outbox = e.spool_upgrade_refresh(pending, &target, now_ms(), budget)?;
            Ok(Some((id, target, outbox)))
        })
        .await?;
        let Some((id, target, outbox)) = ready else {
            return Ok(PushReport::default());
        };
        self.push_outbox(engine, blobs, id, target, outbox).await
    }

    fn check_backoff(&self) -> Result<()> {
        if let Some(until) = self.state().backoff_until
            && Instant::now() < until
        {
            return Err(CoreError::Spool(format!(
                "backing off for {} s after the spool refused an upload",
                until.saturating_duration_since(Instant::now()).as_secs()
            )));
        }
        Ok(())
    }

    async fn push_outbox(
        &self,
        engine: &SharedEngine,
        blobs: &BlobStore,
        id: Identity,
        target: String,
        outbox: crate::engine::Outbox,
    ) -> Result<PushReport> {
        let mut report = PushReport {
            full_refresh_skipped: outbox.refresh_skipped,
            remaining: outbox.truncated,
            ..PushReport::default()
        };
        if outbox.is_empty() {
            return Ok(report);
        }

        // Each file's bytes travel with its content record; read what is here, within budget.
        let mut units: Vec<Unit> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for (item, record) in outbox.content {
            index.insert(item.clone(), units.len());
            units.push(Unit {
                id: item,
                record,
                send_content: true,
                blob: None,
            });
        }
        let mut blob_budget = MAX_BLOB_BYTES_PER_PUSH;
        for (item, record) in outbox.files {
            let Some(blob) = record.content.blob.clone() else {
                continue;
            };
            if blob.size > blob_budget {
                report.remaining = true;
                continue;
            }
            if !blobs.has(&blob).await? {
                continue;
            }
            let bytes = blobs.read_to_vec(&blob).await?;
            blob_budget -= blob.size;
            match index.get(&item).and_then(|&i| units.get_mut(i)) {
                Some(unit) => unit.blob = Some(bytes),
                None => units.push(Unit {
                    id: item,
                    record,
                    send_content: false,
                    blob: Some(bytes),
                }),
            }
        }
        let (planned, left_over) = plan(
            outbox.updates,
            outbox.refresh,
            outbox.burned,
            units,
            &outbox.covered,
        );
        report.remaining |= left_over;
        for planned in planned {
            let encoded = planned.body.encode()?;
            let created = now_secs();
            let device = id.device.clone();
            let mailbox = id.keys.mailbox_id;
            let epoch = id.keys.epoch;
            let envelope_key = id.keys.envelope_key.clone();
            let sealed = tokio::task::spawn_blocking(move || {
                let payload =
                    sign_payload(device.as_signing_key(), &mailbox, epoch, created, &encoded)?;
                seal(&envelope_key, &mailbox, &payload)
            })
            .await
            .map_err(|e| CoreError::Spool(e.to_string()))??;
            let envelope_id = hex::encode(blake3::hash(&sealed).as_bytes());
            let size = u64::try_from(sealed.len()).unwrap_or(u64::MAX);
            match self
                .upload(&id.keys, Bytes::from(sealed), 0, &mut report)
                .await?
            {
                PutOutcome::Stored { .. } => {
                    report.envelopes += 1;
                    report.bytes += size;
                }
                PutOutcome::AlreadyDelivered => report.already_delivered += 1,
                PutOutcome::Refused(refusal) => return Err(self.back_off(&refusal)),
                PutOutcome::PowRequired(_) => {
                    return Err(CoreError::Spool("proof of work was not accepted".into()));
                }
            }
            report.content += planned.content.len();
            report.burns += planned.burned.len();
            report.blobs += planned.blobs.len();
            let uploaded = Uploaded {
                vv: planned.has_updates.then(|| outbox.vv.clone()),
                items: if planned.has_updates {
                    outbox.items.clone()
                } else {
                    Vec::new()
                },
                refresh: outbox.refresh,
                burned: planned.burned,
                content: planned.content,
                blobs: planned.blobs,
                envelope: Some((
                    envelope_id,
                    as_i64(created + ENVELOPE_TTL_SECS + REPLAY_SLACK_SECS),
                )),
            };
            let target = target.clone();
            with_engine(engine, move |e| {
                e.spool_mark_uploaded(&target, &uploaded, now_ms())
            })
            .await?;
        }
        self.state().backoff_until = None;
        Ok(report)
    }

    /// Records parts of the outbox as delivered without uploading them (every member received
    /// them directly). `pending` comes from [`Spool::pending`] before that sync round.
    pub async fn mark_delivered(
        &self,
        engine: &SharedEngine,
        pending: crate::engine::Outbox,
    ) -> Result<()> {
        let id = identity(engine).await?;
        let target = self.url().target(id.keys.epoch);
        let has_updates = !pending.updates.is_empty();
        let uploaded = Uploaded {
            vv: has_updates.then_some(pending.vv),
            items: if has_updates {
                pending.items
            } else {
                Vec::new()
            },
            refresh: false,
            burned: pending.burned,
            content: pending.content.into_iter().map(|(id, _)| id).collect(),
            // File bytes still reach members only when they fetch them; keep offering them.
            blobs: Vec::new(),
            envelope: None,
        };
        with_engine(engine, move |e| {
            e.spool_mark_uploaded(&target, &uploaded, now_ms())
        })
        .await
    }

    /// The outbox as it stands, without a full refresh (see [`Spool::mark_delivered`]).
    pub async fn pending(&self, engine: &SharedEngine) -> Result<crate::engine::Outbox> {
        let id = identity(engine).await?;
        let target = self.url().target(id.keys.epoch);
        let budget = MAX_ENVELOPES_PER_PUSH * (MAX_BODY_LEN - BODY_MARGIN);
        with_engine(engine, move |e| {
            e.spool_outbox(&target, now_ms(), false, budget)
        })
        .await
    }

    /// Fetches and applies envelopes from members (see the module docs). Only a failure to
    /// reach the spool aborts; a bad entry is skipped (and retried after a backoff).
    pub async fn drain(&self, engine: &SharedEngine, blobs: &BlobStore) -> Result<DrainReport> {
        let deadline = Instant::now() + DRAIN_DEADLINE;
        let id = identity(engine).await?;
        let now = now_secs();
        let (seen, members, doc_vv) = with_engine(engine, move |e| {
            e.spool_record_processed(&[], as_i64(now))?;
            Ok((
                e.spool_seen(as_i64(now))?,
                members_digest(&e.devices()),
                e.version_vector(),
            ))
        })
        .await?;
        let mut listed = self.http.list(&id.keys).await?;
        let mut report = DrainReport {
            listed: listed.len(),
            ..DrainReport::default()
        };
        // Forget in-memory entries the spool no longer lists.
        {
            let live: HashSet<[u8; 32]> = listed.iter().map(|l| l.id).collect();
            let mut state = self.state();
            state.not_member.retain(|k, _| live.contains(k));
            state.failed.retain(|k, _| live.contains(k));
            let gone: Vec<[u8; 32]> = state
                .pending
                .keys()
                .filter(|k| !live.contains(*k))
                .copied()
                .collect();
            for k in gone {
                state.forget_pending(&k);
            }
        }
        // Oldest first: expiry is upload time plus a fixed lifetime, in whole seconds; uploads
        // within one second tie and are ordered by id, which is arbitrary but stable.
        listed.sort_by_key(|l| (l.expires_at, l.id));
        let mut budget = MAX_DRAIN_BYTES;
        let mut opened: Vec<Opened> = Vec::new();
        let mut refetch: Vec<Listed> = Vec::new();
        for entry in listed {
            if seen.contains(&hex::encode(entry.id)) {
                continue;
            }
            {
                let state = self.state();
                if let Some(cached) = state.pending.get(&entry.id) {
                    if cached.is_none() {
                        refetch.push(entry);
                    }
                    continue;
                }
                if state.not_member.get(&entry.id) == Some(&members) {
                    report.not_member_cached += 1;
                    continue;
                }
                if state
                    .failed
                    .get(&entry.id)
                    .is_some_and(|(until, _)| Instant::now() < *until)
                {
                    report.more = true;
                    continue;
                }
            }
            if report.fetched >= MAX_DRAIN_ENVELOPES
                || entry.size > budget
                || Instant::now() >= deadline
            {
                report.more = true;
                continue;
            }
            budget -= entry.size;
            if let Some(o) = self
                .fetch_and_open(engine, &id, &entry, members, &mut report)
                .await?
            {
                opened.push(o);
            }
        }
        // Full refreshes first (they need nothing earlier), then oldest first.
        opened.sort_by_key(|o| (!o.body.full, o.expires_at, o.id));
        let changed_since = self.state().pending_vv != doc_vv;
        // A pending envelope whose body was dropped from memory must be fetched again before
        // it can join the round. Only worth it when something might unblock it.
        let retry_possible = changed_since || !opened.is_empty();
        if retry_possible {
            for (entry, size) in refetch.iter().map(|e| (e, e.size)) {
                if report.fetched >= MAX_DRAIN_ENVELOPES
                    || size > budget
                    || Instant::now() >= deadline
                {
                    report.more = true;
                    break;
                }
                budget -= size;
                self.state().forget_pending(&entry.id);
                if let Some(o) = self
                    .fetch_and_open(engine, &id, entry, members, &mut report)
                    .await?
                {
                    self.state().keep_pending(o);
                }
            }
        }
        let mut pending: Vec<std::sync::Arc<Opened>> = if retry_possible {
            self.state().pending.values().flatten().cloned().collect()
        } else {
            Vec::new()
        };
        pending.sort_by_key(|o| (!o.body.full, o.expires_at, o.id));

        // One engine call, one write for the whole round: new envelopes in order, then the
        // envelopes that were waiting for metadata or history.
        let target = self.url().target(id.keys.epoch);
        let mut opened: Vec<std::sync::Arc<Opened>> =
            opened.into_iter().map(std::sync::Arc::new).collect();
        let mut batch: Vec<SpoolEnvelope> = Vec::with_capacity(opened.len() + pending.len());
        for o in opened.iter().chain(pending.iter()) {
            batch.push(spool_envelope(o, now));
        }
        let mut bodies: HashMap<[u8; 32], std::sync::Arc<Opened>> = HashMap::new();
        for o in opened.drain(..).chain(pending.drain(..)) {
            bodies.insert(o.id, o);
        }
        let retry = changed_since;
        let (outcomes, retried) = with_engine(engine, {
            let target = target.clone();
            let batch = batch.clone();
            move |e| e.apply_spool_round(&target, now_ms(), &batch, retry)
        })
        .await?;

        let mut record_after_blobs: Vec<(String, i64)> = Vec::new();
        for (env, outcome) in batch.iter().zip(outcomes.iter()) {
            let Ok(id) = hex::decode(env.envelope_id.as_str()) else {
                continue;
            };
            let Ok(id) = <[u8; 32]>::try_from(id.as_slice()) else {
                continue;
            };
            let Some(opened) = bodies.get(&id) else {
                continue;
            };
            match outcome {
                SpoolEnvelopeOutcome::NotMember => {
                    self.state().forget_pending(&id);
                    self.tally(&mut report, id, Outcome::NotMember);
                }
                SpoolEnvelopeOutcome::Rejected(why) => {
                    self.state().forget_pending(&id);
                    self.tally(&mut report, id, Outcome::Rejected(why.clone()));
                }
                SpoolEnvelopeOutcome::Pending => {
                    self.state().keep_pending_arc(opened.clone());
                }
                SpoolEnvelopeOutcome::Applied {
                    changed,
                    content,
                    burns,
                } => {
                    let stored = if self.state().fail_blobs && !opened.body.blobs.is_empty() {
                        Err(CoreError::Blob("storing file bytes failed (test)".into()))
                    } else {
                        store_blobs(engine, blobs, &opened.body.blobs).await
                    };
                    match stored {
                        Ok(blobs_stored) => {
                            if !opened.body.blobs.is_empty() {
                                record_after_blobs.push((env.envelope_id.clone(), env.until_secs));
                            }
                            self.state().forget_pending(&id);
                            self.tally(
                                &mut report,
                                id,
                                Outcome::Applied {
                                    changed: *changed,
                                    content: *content,
                                    burns: *burns,
                                    blobs: blobs_stored,
                                },
                            );
                        }
                        Err(e) => {
                            self.state().forget_pending(&id);
                            self.tally(
                                &mut report,
                                id,
                                Outcome::Failed(format!("storing file bytes: {e}")),
                            );
                        }
                    }
                }
            }
        }
        if !record_after_blobs.is_empty() {
            with_engine(engine, move |e| {
                e.spool_record_processed(&record_after_blobs, as_i64(now))
            })
            .await?;
        }
        if retried {
            let vv = with_engine(engine, |e| Ok(e.version_vector())).await?;
            self.state().pending_vv = vv;
        }
        report.pending = self.state().pending.len();
        if report.burns_received > 0 || report.content_received > 0 || report.blobs_received > 0 {
            crate::net::reconcile_blobs(engine, blobs).await?;
        }
        Ok(report)
    }

    /// Downloads one entry and opens it. Envelopes that end here (refused, own, non-member,
    /// gone, failed) are counted; only a failure to reach the spool is an error.
    async fn fetch_and_open(
        &self,
        engine: &SharedEngine,
        id: &Identity,
        entry: &Listed,
        members: [u8; 32],
        report: &mut DrainReport,
    ) -> Result<Option<Opened>> {
        let bytes = match self.http.get(&id.keys, entry).await? {
            Fetched::Bytes(bytes) => bytes,
            Fetched::Gone => return Ok(None),
            Fetched::Bad(why) => {
                tracing::warn!(%why, "skipping a spool envelope for now");
                self.state().note_failure(entry.id);
                report.failed += 1;
                report.more = true;
                return Ok(None);
            }
        };
        report.fetched += 1;
        match self.open(engine, id, entry, bytes, members).await {
            Ok(o) => Ok(Some(o)),
            Err(outcome) => {
                self.tally(report, entry.id, outcome);
                Ok(None)
            }
        }
    }

    /// Opens and verifies an envelope: decryption, signature, epoch, age, sender. Envelopes
    /// that go no further are recorded (refused, own) or remembered (non-member).
    async fn open(
        &self,
        engine: &SharedEngine,
        id: &Identity,
        entry: &Listed,
        sealed: Vec<u8>,
        members: [u8; 32],
    ) -> std::result::Result<Opened, Outcome> {
        let now = now_secs();
        let mailbox = id.keys.mailbox_id;
        let epoch = id.keys.epoch;
        let key = id.keys.envelope_key.clone();
        let opened = tokio::task::spawn_blocking(move || -> Result<(u64, [u8; 32], SpoolBody)> {
            let plain = open(&key, &mailbox, &sealed)?;
            let signed = open_payload(&mailbox, epoch, &plain)?;
            Ok((
                signed.created_secs,
                signed.sender,
                SpoolBody::decode(signed.body)?,
            ))
        })
        .await
        .map_err(|e| Outcome::Failed(e.to_string()))?;
        // Remember refused and own envelopes as long as any could be listed, so they are not
        // downloaded again.
        let forget_at = as_i64(now + ENVELOPE_TTL_SECS + REPLAY_SLACK_SECS);
        let record = |outcome: Outcome| {
            let envelope = hex::encode(entry.id);
            async move {
                match with_engine(engine, move |e| {
                    e.spool_record_processed(&[(envelope, forget_at)], as_i64(now))
                })
                .await
                {
                    Ok(()) => outcome,
                    Err(e) => Outcome::Failed(e.to_string()),
                }
            }
        };
        let (created, sender, body) = match opened {
            Ok(parts) => parts,
            Err(e) => return Err(record(Outcome::Rejected(e.to_string())).await),
        };
        if created.saturating_add(ENVELOPE_TTL_SECS + REPLAY_SLACK_SECS) < now {
            return Err(record(Outcome::Rejected("stale envelope (a replay?)".into())).await);
        }
        if sender == id.own {
            return Err(record(Outcome::Own).await);
        }
        let sender_hex = hex::encode(sender);
        let check = sender_hex.clone();
        // A removed sender's notice may still carry the removal it made in the epoch it was
        // removed in (a counter-removal judged with the one that removed it), exactly as a
        // ledger-only sync would deliver it: only its removal records are read, nothing else.
        // Admissions it carries are read too (an honest notice's surviving set may rest on one
        // by a member that is still in); one signed by a removed device is still refused.
        let (admissions, removals) = if body.removals.is_empty() && body.admissions.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            (body.admissions.clone(), body.removals.clone())
        };
        let member = with_engine(engine, move |e| {
            if !e.is_stopped() && e.is_device(&check) {
                return Ok(true);
            }
            // A removed sender's notice may still carry the removal it made in the epoch it was
            // removed in, and a stopped device reads the ledger records even though nothing
            // else of the body may be applied: merge them either way.
            if !admissions.is_empty() || !removals.is_empty() {
                e.merge_ledger(&admissions, &removals)?;
            }
            Ok(!e.is_stopped() && e.is_device(&check))
        })
        .await
        .map_err(|e| Outcome::Failed(e.to_string()))?;
        if !member {
            self.state().not_member.insert(entry.id, members);
            return Err(Outcome::NotMember);
        }
        self.state().not_member.remove(&entry.id);
        let weight = body.updates.len()
            + body.content.iter().map(wire_size).sum::<usize>()
            + body.blobs.iter().map(|b| b.bytes.len() + 64).sum::<usize>();
        Ok(Opened {
            id: entry.id,
            expires_at: entry.expires_at,
            created,
            sender: sender_hex,
            body,
            weight,
        })
    }

    fn tally(&self, report: &mut DrainReport, envelope: [u8; 32], outcome: Outcome) {
        match outcome {
            Outcome::Applied {
                changed,
                content,
                burns,
                blobs,
            } => {
                report.applied += 1;
                report.crdt_changed |= changed;
                report.content_received += content;
                report.burns_received += burns;
                report.blobs_received += blobs;
                self.state().failed.remove(&envelope);
            }
            Outcome::Own => report.own += 1,
            Outcome::Rejected(why) => {
                tracing::warn!(%why, "refused a spool envelope");
                report.rejected += 1;
            }
            Outcome::NotMember => {
                tracing::warn!("refused a spool envelope signed by a device outside this mesh");
                report.not_member += 1;
            }
            Outcome::Failed(why) => {
                tracing::warn!(%why, "a spool envelope failed; retrying later");
                self.state().note_failure(envelope);
                report.failed += 1;
                report.more = true;
            }
        }
    }
}

/// Turns an opened envelope into the batch form the engine applies, with the same replay
/// deadline the per-envelope path used.
fn spool_envelope(opened: &Opened, now: u64) -> SpoolEnvelope {
    let anchor = opened
        .created
        .clamp(now, now.saturating_add(REPLAY_SLACK_SECS));
    let until = as_i64(anchor.saturating_add(ENVELOPE_TTL_SECS + REPLAY_SLACK_SECS));
    let content: Vec<(String, ContentRecord)> = opened
        .body
        .content
        .iter()
        .cloned()
        .filter_map(crate::net::content_record)
        .collect();
    let mut named: Vec<String> = opened
        .body
        .content
        .iter()
        .map(|c| c.item_id.clone())
        .collect();
    named.extend(opened.body.blobs.iter().map(|b| b.item_id.clone()));
    SpoolEnvelope {
        envelope_id: hex::encode(opened.id),
        sender: opened.sender.clone(),
        updates: opened.body.updates.clone(),
        burned: opened.body.burned.clone(),
        content,
        removals: opened.body.removals.clone(),
        admissions: opened.body.admissions.clone(),
        named,
        until_secs: until,
        record_processed: opened.body.blobs.is_empty(),
    }
}

/// Stores file bytes that arrived with content records: only for file items whose content is
/// here, whose bytes are not, and whose hash and size the bytes match exactly.
async fn store_blobs(
    engine: &SharedEngine,
    blobs: &BlobStore,
    files: &[BlobWire],
) -> Result<usize> {
    if files.is_empty() {
        return Ok(0);
    }
    let ids: Vec<String> = files.iter().map(|f| f.item_id.clone()).collect();
    let refs: HashMap<String, BlobRef> = with_engine(engine, move |e| {
        let now = now_ms();
        let wanted: HashSet<String> = e.wanted_blobs(now)?.into_iter().map(|(id, _)| id).collect();
        Ok(ids
            .into_iter()
            .filter(|id| wanted.contains(id))
            .filter_map(|id| {
                let blob = e.item(&id).ok()?.content?.blob?;
                Some((id, blob))
            })
            .collect())
    })
    .await?;
    let mut held = Vec::new();
    for file in files {
        let Some(blob) = refs.get(&file.item_id) else {
            continue;
        };
        if u64::try_from(file.bytes.len()).ok() != Some(blob.size)
            || blake3::hash(&file.bytes).to_hex().as_str() != blob.hash
            || blobs.has(blob).await?
        {
            continue;
        }
        blobs.check_space(blob.size)?;
        let bytes = Bytes::from(file.bytes.clone());
        let data = futures_util::stream::once(async move { Ok(bytes) });
        let (tag, stored) = blobs.import(data).await?;
        if stored == *blob {
            held.push(tag);
        }
    }
    let stored = held.len();
    if stored > 0 {
        // Tags the new bytes for their items; the temporary tags protect them until then.
        crate::net::reconcile_blobs(engine, blobs).await?;
    }
    drop(held);
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_require_https_except_on_loopback() -> Result<()> {
        let u = SpoolUrl::parse(" https://spool.example.com/ ")?;
        assert_eq!(u.as_str(), "https://spool.example.com");
        assert_eq!(u.audience(), "spool.example.com");
        let u = SpoolUrl::parse("https://example.com:8443/scrip/")?;
        assert_eq!(u.as_str(), "https://example.com:8443/scrip");
        assert_eq!(u.audience(), "example.com:8443");
        // The scheme's default port is not part of the audience, so existing deployments keep
        // working unchanged.
        for default in [
            "https://example.com",
            "https://example.com:443",
            "https://example.com:443/scrip/",
        ] {
            let u = SpoolUrl::parse(default)?;
            assert_eq!(u.audience(), "example.com", "{default}");
        }
        for ok in [
            "http://127.0.0.1:8787",
            "http://localhost:1",
            "http://[::1]:9",
        ] {
            let u = SpoolUrl::parse(ok)?;
            let expected = ok.strip_prefix("http://").unwrap_or(ok);
            assert_eq!(u.audience(), expected, "{ok}");
        }
        for bad in [
            "http://spool.example.com",
            "http://10.0.0.1",
            "ftp://example.com",
            "https://user:pw@example.com",
            "https://example.com/?k=v",
            "https://example.com/#secret",
            "not a url",
            "https://",
        ] {
            assert!(SpoolUrl::parse(bad).is_err(), "{bad}");
        }
        assert!(SpoolUrl::parse(&format!("https://e.com/{}", "a".repeat(3000))).is_err());
        Ok(())
    }

    #[test]
    fn outbox_targets_differ_by_url_and_epoch() -> Result<()> {
        let a = SpoolUrl::parse("https://a.example")?;
        let b = SpoolUrl::parse("https://b.example")?;
        assert_ne!(a.target(0), b.target(0));
        assert_ne!(a.target(0), a.target(1));
        Ok(())
    }

    fn unit(n: u8, text_len: usize, blob: Option<usize>) -> Unit {
        Unit {
            id: format!("0190a1b2-0000-7000-8000-0000000000{n:02x}"),
            record: ContentRecord {
                salt: "ab".repeat(32),
                content: crate::model::ItemContent {
                    inline_text: Some("x".repeat(text_len)),
                    ..Default::default()
                },
            },
            send_content: true,
            blob: blob.map(|len| vec![7; len]),
        }
    }

    #[test]
    fn plans_split_large_outboxes_and_keep_files_with_their_records() -> Result<()> {
        let mib = 1024 * 1024;
        // Twelve 3 MiB files: about seven fit one body, so they need two.
        let units = (0..12).map(|n| unit(n, 10, Some(3 * mib))).collect();
        let none = HashSet::new();
        let (planned, left) = plan(vec![1; 100], true, vec!["b".into()], units, &none);
        assert!(!left);
        assert_eq!(planned.len(), 2);
        assert!(planned[0].has_updates && !planned[1].has_updates);
        assert!(planned[0].body.full && !planned[1].body.full);
        assert_eq!(planned[0].burned, ["b"]);
        assert!(planned[1].burned.is_empty());
        for p in &planned {
            assert_eq!(p.body.content.len(), p.body.blobs.len());
            for (c, b) in p.body.content.iter().zip(&p.body.blobs) {
                assert_eq!(c.item_id, b.item_id);
            }
            assert!(p.body.encode()?.len() <= MAX_BODY_LEN);
        }
        // Beyond the per-push envelope cap, the rest waits.
        let many = (0..60).map(|n| unit(n, 10, Some(3 * mib))).collect();
        let all: HashSet<String> = (0..60).map(|n| unit(n, 0, None).id).collect();
        let (planned, left) = plan(Vec::new(), false, Vec::new(), many, &all);
        assert!(left);
        assert_eq!(planned.len(), MAX_ENVELOPES_PER_PUSH);
        // Nothing to send plans nothing.
        let (planned, left) = plan(Vec::new(), false, Vec::new(), Vec::new(), &none);
        assert!(planned.is_empty() && !left);
        Ok(())
    }

    #[test]
    fn content_waits_for_metadata_a_reader_can_have() {
        let covered: HashSet<String> = HashSet::from([unit(1, 0, None).id]);
        // Without updates in this push, only items covered by earlier uploads go.
        let units = vec![unit(1, 10, None), unit(2, 10, None)];
        let (planned, left) = plan(Vec::new(), false, Vec::new(), units, &covered);
        assert!(left);
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].content, [unit(1, 0, None).id]);
        // With them, every item goes.
        let units = vec![unit(1, 10, None), unit(2, 10, None)];
        let (planned, left) = plan(vec![1; 10], false, Vec::new(), units, &covered);
        assert!(!left);
        assert_eq!(planned[0].content.len(), 2);
        // Updates too large for the spool are dropped, and with them uncovered content.
        let units = vec![unit(1, 10, None), unit(2, 10, None)];
        let huge = vec![0; MAX_BODY_LEN];
        let (planned, left) = plan(huge, true, Vec::new(), units, &covered);
        assert!(left);
        assert!(!planned[0].has_updates && !planned[0].body.full);
        assert_eq!(planned[0].content, [unit(1, 0, None).id]);
    }
}
