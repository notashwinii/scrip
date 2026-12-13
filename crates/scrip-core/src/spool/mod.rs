//! Asynchronous delivery through the Blind Spool: a device drops what its mesh has not seen
//! into the mesh's spool mailbox, and members that were asleep or offline drain it later, so
//! two devices converge without ever being online together.
//!
//! **Configuration.** The spool URL is a mesh-wide setting kept in the CRDT (`scrip spool set
//! <URL>` on any member), so every device uses the same mailbox on the same spool. Members are
//! one trust domain, so any of them may change it. Only `https` URLs are accepted, except for
//! loopback hosts (tests and local setups); the URL's host is the audience bound into every
//! request signature and must equal the server's `SCRIP_SPOOL_AUDIENCE`. A URL never carries
//! a key: the mailbox is derived from the mesh secret.
//!
//! **Keys.** Envelopes are sealed and the mailbox owned with [`scrip_proto::SpoolKeys`] of the
//! mesh's current key epoch ([`crate::engine::SPOOL_EPOCH`]); each epoch has its own envelope
//! key and mailbox. Inside, each payload is signed by the sending device's own identity key
//! ([`scrip_proto::spool_payload`]), and a receiver applies nothing unless the signer is in the
//! mesh's `devices` list, so a holder of the mesh secret who is not a member (an ex-member, a
//! stolen device whose entry was removed) cannot inject anything.
//!
//! **Outbox** ([`Spool::push`]). One push uploads, in at most [`MAX_ENVELOPES_PER_PUSH`]
//! envelopes, the CRDT updates since what this device last uploaded (its whole state with the
//! first change after [`crate::engine::SPOOL_FULL_REFRESH_SECS`], so a reader whose earlier
//! envelopes expired can catch up), burned ids not uploaded yet, content records of visible
//! items not uploaded yet, and the bytes of files up to [`crate::engine::SPOOL_MAX_BLOB`] (at
//! most [`MAX_BLOB_BYTES_PER_PUSH`] per push; larger files stay peer to peer). What reached the
//! spool is recorded per part, so a failed push resumes where it stopped. The first upload to
//! a fresh mailbox solves the spool's proof of work off the async runtime. A full mailbox or
//! spool, or a busy one, makes pushes back off for a while.
//!
//! **Inbox** ([`Spool::drain`]). Lists the mailbox, downloads envelopes not yet processed
//! (oldest first, at most [`MAX_DRAIN_ENVELOPES`] and [`MAX_DRAIN_BYTES`] per drain), checks
//! each one's hash, opens it, verifies the signature and the signer's membership, then applies
//! it through the same engine paths as peer-to-peer sync (CRDT import, burns by value, content
//! that must open its item's commitment, file bytes that must match the item's hash). Updates
//! that depend on history this device lacks are retried after the other envelopes. Processed
//! ids are remembered until a replay would be older than the spool's 48 h lifetime plus
//! [`REPLAY_SLACK_SECS`], and older payloads are refused, so a replay is never re-applied (and
//! applying is idempotent anyway).
//!
//! **Deletion.** All members share one mailbox, so no reader can delete what it consumed;
//! envelopes simply expire after 48 h. Copies of content burned meanwhile therefore stay on the
//! spool, encrypted, until they expire (the spool operator never has the key).

pub mod http;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use bytes::Bytes;
use scrip_proto::envelope::{open, seal};
use scrip_proto::frames::ContentWire;
use scrip_proto::spool_payload::{
    BlobWire, MAX_BODY_BLOBS, MAX_BODY_LEN, MAX_BODY_RECORDS, SpoolBody, open_payload, sign_payload,
};
use scrip_proto::{MailboxId, MeshSecret, SpoolKeys};
use serde::{Deserialize, Serialize};

use crate::blobs::BlobStore;
use crate::engine::{Engine, SPOOL_EPOCH, Uploaded, now_ms};
use crate::error::{CoreError, Result};
use crate::model::{BlobRef, ContentRecord};
use crate::net::{SharedEngine, with_engine};
pub use http::{Listed, PutOutcome, Refusal, SpoolHttp};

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
        let audience = url
            .host_str()
            .ok_or_else(|| bad("needs a host"))?
            .to_owned();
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

    /// The host name bound into request signatures.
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
    /// Envelopes stored (or found already delivered).
    pub envelopes: usize,
    pub bytes: u64,
    pub content: usize,
    pub burns: usize,
    pub blobs: usize,
    /// Whether this push had to solve the spool's proof of work.
    pub pow: bool,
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
    /// Envelopes refused: unreadable, badly signed, stale, or malformed.
    pub rejected: usize,
    /// Envelopes signed by a device that is not a member (kept for a later drain, in case it
    /// is a member this device has not learned about yet).
    pub not_member: usize,
    /// Envelopes whose updates need history this device lacks (retried by later drains).
    pub pending: usize,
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
    /// Applied burns and content, but the updates need history this device lacks.
    Pending,
}

#[derive(Default)]
struct State {
    backoff_until: Option<Instant>,
    /// Envelopes from non-members, with the member count when they were refused: retried only
    /// once membership changes.
    not_member: HashMap<[u8; 32], usize>,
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
    let (mesh, node) = with_engine(engine, |e| {
        Ok((e.mesh_secret()?, zeroize::Zeroizing::new(e.node_secret()?)))
    })
    .await?;
    let device = iroh::SecretKey::from_bytes(&node);
    Ok(Identity {
        keys: MeshSecret::spool_keys(&mesh, SPOOL_EPOCH),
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

/// Packs the outbox into at most [`MAX_ENVELOPES_PER_PUSH`] bodies; returns them and whether
/// anything was left for a later push.
fn plan(updates: Vec<u8>, burned: Vec<String>, units: Vec<Unit>) -> (Vec<Planned>, bool) {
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
            burned: burned.clone(),
            ..SpoolBody::default()
        },
        has_updates,
        burned,
        content: Vec::new(),
        blobs: Vec::new(),
    };
    let mut done = Vec::new();
    for unit in units {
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
            done.push(std::mem::replace(
                &mut current,
                Planned {
                    body: SpoolBody::default(),
                    has_updates: false,
                    burned: Vec::new(),
                    content: Vec::new(),
                    blobs: Vec::new(),
                },
            ));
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

    /// Uploads what the mesh has not seen from this device yet (see the module docs). Returns
    /// at once with an error while backing off after a refusal.
    pub async fn push(&self, engine: &SharedEngine, blobs: &BlobStore) -> Result<PushReport> {
        if let Some(until) = self.state().backoff_until
            && Instant::now() < until
        {
            return Err(CoreError::Spool(format!(
                "backing off for {} s after the spool refused an upload",
                until.saturating_duration_since(Instant::now()).as_secs()
            )));
        }
        let id = identity(engine).await?;
        let target = self.url().target(SPOOL_EPOCH);
        let outbox = with_engine(engine, {
            let target = target.clone();
            move |e| e.spool_outbox(&target, now_ms(), true)
        })
        .await?;
        let mut report = PushReport::default();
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
        let (planned, left_over) = plan(outbox.updates, outbox.burned, units);
        report.remaining |= left_over;
        for planned in planned {
            let encoded = planned.body.encode()?;
            let created = now_secs();
            let device = id.device.clone();
            let mailbox = id.keys.mailbox_id;
            let envelope_key = id.keys.envelope_key.clone();
            let sealed = tokio::task::spawn_blocking(move || {
                let payload = sign_payload(
                    device.as_signing_key(),
                    &mailbox,
                    SPOOL_EPOCH,
                    created,
                    &encoded,
                )?;
                seal(&envelope_key, &mailbox, &payload)
            })
            .await
            .map_err(|e| CoreError::Spool(e.to_string()))??;
            let envelope_id = hex::encode(blake3::hash(&sealed).as_bytes());
            let size = u64::try_from(sealed.len()).unwrap_or(u64::MAX);
            match self.http.put(&id.keys, Bytes::from(sealed)).await? {
                PutOutcome::Stored { pow, .. } => report.pow |= pow,
                PutOutcome::AlreadyDelivered => {}
                PutOutcome::Refused(refusal) => return Err(self.back_off(&refusal)),
            }
            report.envelopes += 1;
            report.bytes += size;
            report.content += planned.content.len();
            report.burns += planned.burned.len();
            report.blobs += planned.blobs.len();
            let uploaded = Uploaded {
                vv: planned.has_updates.then(|| outbox.vv.clone()),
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
    /// them directly). `pending` comes from [`Engine::spool_outbox`] before that sync round.
    pub async fn mark_delivered(
        &self,
        engine: &SharedEngine,
        pending: crate::engine::Outbox,
    ) -> Result<()> {
        let target = self.url().target(SPOOL_EPOCH);
        let uploaded = Uploaded {
            vv: (!pending.updates.is_empty()).then_some(pending.vv),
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

    /// The outbox as it stands (see [`Spool::mark_delivered`]).
    pub async fn pending(&self, engine: &SharedEngine) -> Result<crate::engine::Outbox> {
        let target = self.url().target(SPOOL_EPOCH);
        with_engine(engine, move |e| e.spool_outbox(&target, now_ms(), false)).await
    }

    /// Fetches and applies envelopes from members (see the module docs).
    pub async fn drain(&self, engine: &SharedEngine, blobs: &BlobStore) -> Result<DrainReport> {
        let id = identity(engine).await?;
        let now = now_secs();
        let seen = with_engine(engine, move |e| {
            e.spool_record_processed(&[], as_i64(now))?;
            e.spool_seen(as_i64(now))
        })
        .await?;
        let members = with_engine(engine, |e| Ok(e.devices().len())).await?;
        let mut listed = self.http.list(&id.keys).await?;
        let mut report = DrainReport {
            listed: listed.len(),
            ..DrainReport::default()
        };
        // Oldest first: expiry is upload time plus a fixed lifetime.
        listed.sort_by_key(|l| (l.expires_at, l.id));
        let mut budget = MAX_DRAIN_BYTES;
        let mut pending: Vec<(Listed, Vec<u8>)> = Vec::new();
        for entry in listed {
            if seen.contains(&hex::encode(entry.id)) {
                continue;
            }
            if self
                .state()
                .not_member
                .get(&entry.id)
                .is_some_and(|&count| count == members)
            {
                report.not_member += 1;
                continue;
            }
            if report.fetched >= MAX_DRAIN_ENVELOPES || entry.size > budget {
                report.more = true;
                continue;
            }
            let bytes = match self.http.get(&id.keys, &entry).await {
                Ok(bytes) => bytes,
                // Gone since listing (expired or deleted): nothing to do.
                Err(CoreError::Spool(m)) if m.contains("not_found") => continue,
                Err(e) => return Err(e),
            };
            budget -= entry.size;
            report.fetched += 1;
            match self
                .process(engine, blobs, &id, &entry, &bytes, members)
                .await?
            {
                Outcome::Pending => pending.push((entry, bytes)),
                outcome => tally(&mut report, outcome),
            }
        }
        // Updates that needed history may apply now that the other envelopes did.
        for _ in 0..3 {
            if pending.is_empty() {
                break;
            }
            let mut still = Vec::new();
            let mut progressed = false;
            for (entry, bytes) in pending {
                match self
                    .process(engine, blobs, &id, &entry, &bytes, members)
                    .await?
                {
                    Outcome::Pending => still.push((entry, bytes)),
                    outcome => {
                        progressed = true;
                        tally(&mut report, outcome);
                    }
                }
            }
            pending = still;
            if !progressed {
                break;
            }
        }
        report.pending = pending.len();
        if report.burns_received > 0 || report.content_received > 0 || report.blobs_received > 0 {
            crate::net::reconcile_blobs(engine, blobs).await?;
        }
        Ok(report)
    }

    /// Opens, verifies and applies one envelope.
    async fn process(
        &self,
        engine: &SharedEngine,
        blobs: &BlobStore,
        id: &Identity,
        entry: &Listed,
        bytes: &[u8],
        members: usize,
    ) -> Result<Outcome> {
        let now = now_secs();
        let envelope_hex = hex::encode(entry.id);
        let mailbox = id.keys.mailbox_id;
        let key = id.keys.envelope_key.clone();
        let sealed = bytes.to_vec();
        let opened = tokio::task::spawn_blocking(move || -> Result<(u64, [u8; 32], SpoolBody)> {
            let plain = open(&key, &mailbox, &sealed)?;
            let signed = open_payload(&mailbox, SPOOL_EPOCH, &plain)?;
            Ok((
                signed.created_secs,
                signed.sender,
                SpoolBody::decode(signed.body)?,
            ))
        })
        .await
        .map_err(|e| CoreError::Spool(e.to_string()))?;
        // Remember refused and own envelopes as long as any could be listed, so they are not
        // downloaded again.
        let forget_at = as_i64(now + ENVELOPE_TTL_SECS + REPLAY_SLACK_SECS);
        let record = |until: i64| {
            let id = envelope_hex.clone();
            move |e: &mut Engine| e.spool_record_processed(&[(id, until)], as_i64(now))
        };
        let (created, sender, body) = match opened {
            Ok(parts) => parts,
            Err(e) => {
                with_engine(engine, record(forget_at)).await?;
                return Ok(Outcome::Rejected(e.to_string()));
            }
        };
        if created.saturating_add(ENVELOPE_TTL_SECS + REPLAY_SLACK_SECS) < now {
            with_engine(engine, record(forget_at)).await?;
            return Ok(Outcome::Rejected("stale envelope (a replay?)".into()));
        }
        if sender == id.own {
            with_engine(engine, record(forget_at)).await?;
            return Ok(Outcome::Own);
        }
        let sender_hex = hex::encode(sender);
        let member = with_engine(engine, move |e| Ok(e.is_device(&sender_hex))).await?;
        if !member {
            self.state().not_member.insert(entry.id, members);
            return Ok(Outcome::NotMember);
        }
        self.state().not_member.remove(&entry.id);

        // A replay is refused as stale once `created` is this old; until then the id is kept. A
        // sender clock ahead of ours is capped so a future-dated payload is not kept forever.
        let anchor = created.clamp(now, now + REPLAY_SLACK_SECS);
        let until = as_i64(anchor + ENVELOPE_TTL_SECS + REPLAY_SLACK_SECS);
        let target = self.url().target(SPOOL_EPOCH);
        let SpoolBody {
            updates,
            burned,
            content,
            blobs: files,
        } = body;
        let records: Vec<(String, ContentRecord)> = content
            .into_iter()
            .filter_map(crate::net::content_record)
            .collect();
        let processed = envelope_hex.clone();
        let applied = with_engine(engine, move |e| {
            let now_ms = now_ms();
            let was_clean = e.spool_outbox_clean(&target)?;
            let mut burns = e.apply_peer_burns(&burned, now_ms)?;
            let (changed, complete) = if updates.is_empty() {
                (false, true)
            } else {
                match e.apply_remote(&updates, now_ms) {
                    Ok(changed) => (changed, true),
                    Err(CoreError::Invalid(m)) if m == crate::doc::MISSING_HISTORY => {
                        (false, false)
                    }
                    Err(e) => return Err(e),
                }
            };
            // Burns for items that only just arrived with these updates.
            burns += e.apply_peer_burns(&burned, now_ms)?;
            let content = if records.is_empty() {
                Vec::new()
            } else {
                e.import_content_ids(records, now_ms)?
            };
            if complete {
                // What came from the spool is there already: never echo it back.
                e.spool_note_received(&target, was_clean, &burned, &content)?;
                e.spool_record_processed(&[(processed, until)], as_i64(now))?;
            }
            Ok((changed, complete, content.len(), burns))
        })
        .await;
        let (changed, complete, content, burns) = match applied {
            Ok(parts) => parts,
            // Malformed updates: refuse the envelope for good.
            Err(CoreError::Crdt(m) | CoreError::Invalid(m)) => {
                with_engine(engine, record(forget_at)).await?;
                return Ok(Outcome::Rejected(m));
            }
            Err(e) => return Err(e),
        };
        let blobs_stored = store_blobs(engine, blobs, files).await?;
        if !complete {
            return Ok(Outcome::Pending);
        }
        Ok(Outcome::Applied {
            changed,
            content,
            burns,
            blobs: blobs_stored,
        })
    }
}

fn tally(report: &mut DrainReport, outcome: Outcome) {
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
        Outcome::Pending => report.pending += 1,
    }
}

/// Stores file bytes that arrived with content records: only for file items whose content is
/// here, whose bytes are not, and whose hash and size the bytes match exactly.
async fn store_blobs(
    engine: &SharedEngine,
    blobs: &BlobStore,
    files: Vec<BlobWire>,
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
        let data = futures_util::stream::once(async move { Ok(Bytes::from(file.bytes)) });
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
        assert_eq!(u.audience(), "example.com");
        for ok in [
            "http://127.0.0.1:8787",
            "http://localhost:1",
            "http://[::1]:9",
        ] {
            assert!(SpoolUrl::parse(ok).is_ok(), "{ok}");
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
        let (planned, left) = plan(vec![1; 100], vec!["b".into()], units);
        assert!(!left);
        assert_eq!(planned.len(), 2);
        assert!(planned[0].has_updates && !planned[1].has_updates);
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
        let (planned, left) = plan(Vec::new(), Vec::new(), many);
        assert!(left);
        assert_eq!(planned.len(), MAX_ENVELOPES_PER_PUSH);
        // Nothing to send plans nothing.
        let (planned, left) = plan(Vec::new(), Vec::new(), Vec::new());
        assert!(planned.is_empty() && !left);
        Ok(())
    }
}
