//! Mesh networking over iroh: pairing (`/scrip/pair/5`) and sync (`/scrip/sync/4`).
//!
//! Membership is the signed ledger ([`crate::ledger`]): admissions signed by members, and
//! removal records that each commit to the surviving members and extend a hash chain. The CRDT
//! `devices` map only names devices; nothing a peer writes there (or deletes) makes a device a
//! member or undoes a removal. Any member may sync with any other and admit a new device by
//! pairing, so a mesh is one trust domain. Every inbound sync is checked against the ledger
//! using the peer's TLS-authenticated `EndpointId`; every outbound sync refuses non-members.
//!
//! # Removing a device
//!
//! Any member may remove another ([`crate::Engine::remove_device`]); a device removes itself by
//! leaving. The remover's iroh key signs a record naming the target, the next key epoch, the
//! hashes of the old and new mesh secrets, the chain hash it extends and the complete set of
//! surviving members ([`scrip_proto::removal`]). The ledger adopts at most one record per epoch:
//! a record whose signer is removed by another record of the same epoch never wins, a mutual
//! removal adopts neither secret and the lowest survivor rotates again, and a removed device
//! cannot backdate a record before its own removal. Every device judges an epoch over the same
//! records; a device whose own removal wins stops before that epoch instead of adopting
//! anything else.
//!
//! After the proofs, both sides exchange their signed records (`Ledger`, no secrets) and merge
//! them, then send the secrets of their adopted chain (`Rotate`), but only to a peer that is
//! still a member after the merge. A receiver stores a secret only for an epoch whose adopted
//! record names its hash, so a forged or jumping chain changes nothing. A removed device can
//! still prove an old secret to deliver its records (they are judged like any other), but the
//! exchange stops there: no secret and no data.
//!
//! A member that is behind still authenticates with an older secret it holds (the proof MAC
//! covers each epoch and that epoch's secret hash), so it can receive the chain; old-epoch
//! proofs count only for current members. A member that is offline at removal time gets the
//! records at its next sync with any member; the remover also drops a notice (the signed record,
//! no secret) into the *old* spool mailbox, persisted and repeated until it expires, which a
//! stale member still drains. Background sync retries unreached members. A removed device keeps
//! every clip, file and note it already had and the old secret; it cannot get new clips or open
//! drops sealed for the new epoch. Old mailbox drops stay readable to it until they expire, and
//! a member that has not heard of the removal yet still trusts it until it syncs or reads the
//! notice. Pairing refuses a removed node id, so a removed device must leave (which wipes it and
//! gives it a new identity).
//!
//! ```text
//! I → R  Challenge{n_I}
//! R → I  Proof{n_R, proof(epoch, H(secret)) for each accepted epoch}
//! I → R  Proof{n_I, ...}
//! both   Ledger{admissions, removals}   (signed records, no secrets)
//! both   Rotate{(epoch, secret)…}       (only to a current member; checked against the chain)
//! I → R  Hello{vv_I}, Burned*           (or Leave, below)
//! R → I  Hello{vv_R}, Burned*, Updates*, ...        (as before)
//! ```
//!
//! Leaving is the same handshake with `Leave` instead of `Hello`: the responder signs a removal
//! record, rotates, and answers `Left{epoch}`; the leaver asks members one at a time and stops
//! at the first answer (one leave, one record), then wipes itself. The sync and pairing ALPNs
//! are versioned, so an older peer is told to update.
//!
//! Pairing makes both devices show the same six-digit code at the same time. The joiner dials
//! first: the inviter can derive the code only once it has the joining device's id, so it has to
//! accept the request before either person is asked. On one bi-directional stream, initiator
//! `J` (joiner) and responder `I` (inviter):
//!
//! ```text
//! J → I  Request{token, device_name}
//! I → J  Proceed                        (the token matched an open invite)
//!        both devices now show the code and ask their person
//! J → I  Decision{approve}
//! I → J  Accept{secrets, checkpoint, admissions, removals, inviter_name}
//!                                       (only when both approved)
//!   or   Reject{reason}
//! ```
//!
//! The inviter admits the joiner by signing an admission record bound to its current epoch and
//! chain hash; the joiner takes the inviter's ledger checkpoint and verifies the records it is
//! handed, so both compute the same members. The inviter fails closed: if it cannot check that
//! the joiner was never removed, it admits no one.
//!
//! Neither side trusts the other's approval: the inviter records the joiner and releases the
//! mesh secret only after *its* person approved and it read `Decision{approve: true}`, and the
//! joiner adopts the secret (atomically with recording the inviter) only after *its* person
//! approved and `Accept` arrived. A decline or timeout on either side aborts both, and the
//! outcome is reported to the invite request (so it never reports a join that did not happen).
//! The invite is redeemed only on admission; the service running the invitation withdraws it
//! when its request ends without one, while the bare protocol keeps it open. The code still binds
//! both device ids and the token. An admitted device
//! whose `Accept` was lost may retry briefly; the inviter then answers `Proceed` again and takes
//! the joiner's decision without asking its own person a second time. The protocol version is in
//! the ALPN, so an older peer is reported as needing an update instead of being left to wait for
//! a handshake that cannot complete.
//!
//! Sync is a fixed exchange on one bi-directional stream, initiator `I`, responder `R`:
//!
//! ```text
//! I → R  Challenge{n_I}
//! R → I  Proof{n_R, macs…}
//! I → R  Proof{n_I, macs…}
//! both   Ledger{…}, then Rotate{…}       (see above)
//! I → R  Hello{vv_I}, Burned*(I's burned set)
//! R → I  Hello{vv_R}, Burned*(R's burned set), Updates*(what I lacks)
//! I → R  Updates*(what R lacks), Want{ids I lacks content for}
//! R → I  Content*(for I), Want{ids R lacks content for}
//! I → R  Content*(for R), Bye{digest_I}
//! R → I  Bye{digest_R}            (after R has stored everything)
//! ```
//!
//! Both sides prove they hold a mesh secret before anything else is sent: each `mac` is
//! [`scrip_proto::keys::sync_proof`] over the role, both endpoint ids, both fresh nonces, the
//! epoch and the hash of that epoch's secret, so a proof cannot be replayed into another session,
//! reflected back, or reused for another epoch or secret. Membership in `devices` alone is not
//! enough, because a member can relay another mesh's history and with it foreign device entries.
//!
//! The closing `Bye` from `R` means a completed `sync_with` guarantees the peer has durably
//! applied every update and content record it was sent. Burned sets travel by value, first,
//! because CRDT operation ids are not authenticated: a member forging ops under another
//! device's id can make that device's later CRDT exchange fail or drop its burn operations, and
//! burns must still arrive. Each `Bye` carries a canonical state digest;
//! [`SyncReport::state_matches`] is false when the two documents still differ after a full
//! exchange (a concurrent local edit, or forged operations if it persists).
//!
//! `*` marks chunked frames (`more: true` until the last). Sizes are bounded by
//! [`scrip_proto::frames`] limits and the whole exchange by [`SYNC_TIMEOUT`].
//!
//! File bytes travel separately, over `iroh_blobs::ALPN`, after a sync; see [`blobs`] for how
//! that protocol is restricted to members and to files currently in this device's feed.

pub mod blobs;
mod wire;

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use std::time::Duration;
use tokio::sync::Semaphore;

use iroh::address_lookup::dns::DnsAddressLookup;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::address_lookup::pkarr::{PkarrPublisher, PkarrResolver};
use iroh::endpoint::{Connection, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr};
use scrip_proto::frames::{MAX_SYNC_CONTENT, MAX_WANT_IDS, PairFrame, SecretProof, SyncFrame};
use scrip_proto::keys::{SyncRole, random_bytes, sync_proof, verify_sync_proof};
use scrip_proto::ticket::{PairingTicket, pairing_code};
use scrip_proto::{
    MeshSecret, OLDER_PAIR_ALPNS, OLDER_SYNC_ALPNS, RemovalRecord, SCRIP_PAIR_ALPN, SCRIP_SYNC_ALPN,
};

use crate::blobs::BlobStore;
use crate::doc::clamp_device_name;
use crate::engine::{Engine, PairingGrant, now_ms};
use crate::error::{CoreError, Result};
use crate::model::Item;
use wire::{FrameReader, FrameWriter, content_from_wire, content_to_wire};

pub const SYNC_TIMEOUT: Duration = Duration::from_secs(120);
/// Whole pairing exchange, including the time a person takes to compare codes and approve.
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(180);
/// How long a person has to approve a pairing request.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(150);
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// How long to try reaching a member before giving up on this round (it is probably offline).
/// Kept short so one asleep device cannot hold up a whole sync round; an exchange that does
/// connect still gets the full [`SYNC_TIMEOUT`]. A cold relay-only connect on a poor mobile link
/// needs the larger part of this.
const REACH_TIMEOUT: Duration = Duration::from_secs(6);
/// How long a file transfer may take to connect (larger than [`REACH_TIMEOUT`] because the
/// transfer is not part of a sync round).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Concurrent inbound connections served per ALPN.
const MAX_INBOUND_SYNC: usize = 8;
/// Attempts of one outbound sync that the peer turned away as busy (it was still closing the
/// previous sync with this device), and the backoff between them (times the attempt number).
const SYNC_ATTEMPTS: u32 = 4;
const SYNC_RETRY_BACKOFF: Duration = Duration::from_millis(250);
/// Refusals that retrying cannot change.
const PERMANENT_REFUSALS: [&str; 4] = [
    "not a mesh member",
    "leaving the mesh",
    "removed",
    "sync failed",
];
const MAX_INBOUND_PAIR: usize = 4;
/// How long an inbound connection may wait for a free slot before it is refused.
const SLOT_WAIT: Duration = Duration::from_secs(10);
/// An inbound sync must prove mesh membership this quickly (an honest peer needs one round trip).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// A joiner must send its pairing request this quickly (an honest one sends it immediately).
const PAIR_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Pairing attempts made by `join` before giving up (the inviter may be momentarily busy).
const PAIR_ATTEMPTS: u32 = 3;
/// How long the joiner waits for the inviter's answer after sending its decision.
const DECISION_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a probe of the first pairing ALPN may take before a failed connection is reported
/// as it is (the peer is offline or unreachable, not out of date).
const OLDER_PROTOCOL_PROBE: Duration = Duration::from_secs(5);
/// Delay before a failed pairing attempt is retried, multiplied by the attempt number.
pub const PAIR_RETRY_BACKOFF: Duration = Duration::from_millis(500);
/// How long `invite` waits for the relay connection so the invite can carry its URL.
const RELAY_WAIT: Duration = Duration::from_secs(5);
/// Pairing connections allowed to queue for a slot; beyond this they are refused at once.
const MAX_PAIR_WAITERS: usize = 16;
/// How long a joiner that was accepted may retry and receive the same acceptance again
/// (covers an `Accept` frame lost in transit).
const REDEEM_REPLAY: Duration = Duration::from_secs(30);

pub type SharedEngine = Arc<Mutex<Engine>>;

/// Runs `f` against the engine on a blocking thread (engine calls do SQLite fsyncs).
pub async fn with_engine<T, F>(engine: &SharedEngine, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut Engine) -> Result<T> + Send + 'static,
{
    let engine = engine.clone();
    tokio::task::spawn_blocking(move || {
        let mut guard = match engine.lock() {
            Ok(guard) => guard,
            // A panic mid-operation may have left memory inconsistent: reload it from disk.
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.recover()?;
                engine.clear_poison();
                guard
            }
        };
        f(&mut guard)
    })
    .await
    .map_err(|e| CoreError::Net(e.to_string()))?
}

fn net<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Net(e.to_string())
}

fn now_secs() -> u64 {
    u64::try_from(now_ms() / 1000).unwrap_or(0)
}

/// What a person is asked to confirm while pairing: who the other device is and the six-digit
/// code that must match on both screens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingPrompt {
    /// Hex node id of the other device.
    pub peer_id: String,
    /// The other device's self-chosen name (sanitized; empty when not yet known).
    pub peer_name: String,
    /// The code to compare, e.g. `482-193`.
    pub code: String,
}

/// What became of a pairing after the inviter's person answered, reported back to the invite
/// request so it can wait for the admission instead of guessing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairOutcome {
    /// The joining device was recorded and received the mesh secret.
    Admitted,
    /// The joining person declined, or the joining device stopped waiting.
    JoinerDeclined,
    /// The pairing failed after this person approved (a lost connection, a busy device, a
    /// database error). Nothing was recorded.
    Failed(String),
}

/// The two ends of a [`PairOutcome`] report, handed to the prompt with the question. The
/// exchange keeps the sending halves: dropping the abort sender tells the invite request that
/// nobody waits for the person's answer any more, and the outcome sender reports the final
/// result.
pub struct PairingReport {
    pub(crate) abandoned: tokio::sync::oneshot::Receiver<()>,
    pub(crate) outcome: tokio::sync::oneshot::Receiver<PairOutcome>,
}

impl PairingReport {
    /// A report with no listener: the joining side has no invite request to report to.
    pub(crate) fn unused() -> Self {
        let (_abandoned, abandoned) = tokio::sync::oneshot::channel();
        let (_outcome, outcome) = tokio::sync::oneshot::channel();
        Self { abandoned, outcome }
    }
}

impl std::fmt::Debug for PairingReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PairingReport")
    }
}

/// Asks a person to confirm a pairing; resolves to `true` only on explicit approval. The
/// [`PairingReport`] carries the eventual outcome out to the invite request.
pub type Confirm = Arc<
    dyn Fn(PairingPrompt, PairingReport) -> Pin<Box<dyn Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

/// Approves every pairing without asking anyone. For tests and scripted headless setups only:
/// with it, anyone holding a leaked invite joins silently.
#[cfg(any(test, feature = "test-helpers"))]
pub fn approve_all() -> Confirm {
    Arc::new(|_, _| Box::pin(async { true }))
}

/// Whether a direct address may be published in an invite.
///
/// Offline mode keeps private LAN and loopback addresses because direct dialing is the only way
/// devices can reach each other there. Online, pairing goes through the relay (and the public
/// address lookup), so loopback, link-local, RFC1918, CGNAT and IPv6 ULA addresses are dropped:
/// an invite is often screenshotted or pasted elsewhere.
fn invite_address_allowed(ip: std::net::IpAddr, offline: bool) -> bool {
    // Compare IPv4-mapped IPv6 the same as plain IPv4.
    let ip = match ip {
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, std::net::IpAddr::V4),
        std::net::IpAddr::V4(_) => ip,
    };
    let private = match ip {
        std::net::IpAddr::V4(v4) => {
            let [first, second, ..] = v4.octets();
            v4.is_private() || (first == 100 && (64..=127).contains(&second))
        }
        // IPv6 unique local addresses (fc00::/7).
        std::net::IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00,
    };
    let link_local = match ip {
        std::net::IpAddr::V4(v4) => v4.is_link_local(),
        std::net::IpAddr::V6(v6) => v6.is_unicast_link_local(),
    };
    if ip.is_unspecified() || link_local {
        return false;
    }
    if ip.is_loopback() {
        return offline;
    }
    offline || !private
}

#[derive(Clone)]
pub struct NetConfig {
    pub device_name: String,
    /// Disable relays and address lookup: direct addresses only (tests, offline LAN).
    pub offline: bool,
    pub bind: SocketAddr,
    /// Called on the inviting device for every joiner that presents a valid invite.
    pub approve_joiner: Confirm,
    /// Delay before retrying a failed pairing exchange, multiplied by the attempt number.
    /// Production uses [`PAIR_RETRY_BACKOFF`]; tests shorten it so a retry does not stall them.
    pub pair_retry_backoff: Duration,
    /// How long a person has to answer a pairing code on this device. Production uses
    /// [`APPROVAL_TIMEOUT`]; tests shorten it so a timeout does not stall them.
    pub approval_timeout: Duration,
    /// Signalled after an inbound sync applied new clips, so the service can react without
    /// waiting for its own next round (the incoming clipboard direction uses this).
    pub imported: Option<Arc<tokio::sync::Notify>>,
    /// Called with every signed removal record this node creates (an inbound leave), so the
    /// service can pass the new secret on to the other members soon. Its old-epoch spool notice
    /// is already queued by the engine.
    pub removal_made: Option<RemovalMade>,
}

/// A callback for removal records created by the node.
pub type RemovalMade = Arc<dyn Fn(RemovalRecord) + Send + Sync>;

impl std::fmt::Debug for NetConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetConfig")
            .field("device_name", &self.device_name)
            .field("offline", &self.offline)
            .field("bind", &self.bind)
            .field("pair_retry_backoff", &self.pair_retry_backoff)
            .field("approval_timeout", &self.approval_timeout)
            .finish_non_exhaustive()
    }
}

/// What a leave request achieved: the members that removed this device (and rotated), and those
/// that could not be reached before one did. The others learn from the member that removed
/// this device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeaveReport {
    /// The hex node id that removed this device (at most one: one removal per leave).
    pub notified: Vec<String>,
    /// Hex node ids tried first that could not be reached (offline, or busy).
    pub unreached: Vec<String>,
}

/// What one sync moved, for logging and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub crdt_changed: bool,
    pub content_received: usize,
    pub content_sent: usize,
    /// Burns learned by value that the CRDT had not delivered.
    pub burns_received: usize,
    /// Whether both sides ended with an identical document state.
    pub state_matches: bool,
}

/// Outstanding invites, keyed by nothing: tokens are compared in constant time on use.
type Invites = Arc<Mutex<Vec<PairingTicket>>>;

pub struct MeshNode {
    router: Router,
    engine: SharedEngine,
    blobs: BlobStore,
    fetcher: blobs::Fetcher,
    invites: Invites,
    config: NetConfig,
    known: MemoryLookup,
}

impl MeshNode {
    /// Starts the node: binds the endpoint and serves pairing, sync and (gated) file blobs from
    /// `blobs`.
    pub async fn spawn(
        engine: SharedEngine,
        blobs: BlobStore,
        mut config: NetConfig,
    ) -> Result<Self> {
        config.device_name = clamp_device_name(&config.device_name);
        let secret = zeroize::Zeroizing::new(with_engine(&engine, Engine::node_secret).await?);
        let mut builder =
            Endpoint::builder(presets::Minimal).secret_key(SecretKey::from_bytes(&secret));
        // Addresses learned from invites, so members can be dialled by id alone.
        let known = MemoryLookup::new();
        builder = if config.offline {
            builder
                .relay_mode(RelayMode::Disabled)
                .clear_address_lookup()
                .address_lookup(known.clone())
        } else {
            // Online, a device also publishes its home relay and addresses under its id, signed
            // with its key, and resolves other members' the same way (n0's DNS service), so
            // members find each other after address changes and restarts.
            builder
                .relay_mode(RelayMode::Default)
                .address_lookup(known.clone())
                .address_lookup(PkarrPublisher::n0_dns())
                .address_lookup(PkarrResolver::n0_dns())
                .address_lookup(DnsAddressLookup::n0_dns())
        };
        // No UPnP/NAT-PMP/PCP: opening router ports (and leaking the mapped address into invites)
        // is not worth it when relays handle NAT traversal.
        builder = builder.portmapper_config(iroh::endpoint::PortmapperConfig::Disabled);
        let endpoint = builder
            .bind_addr(config.bind)
            .map_err(net)?
            .bind()
            .await
            .map_err(net)?;

        let invites: Invites = Arc::default();
        let endpoint_id = endpoint.id();
        let own_id = hex::encode(endpoint_id.as_bytes());
        with_engine(&engine, {
            let (id, name) = (own_id, config.device_name.clone());
            move |e| e.register_self(&id, &name, now_ms())
        })
        .await?;

        // Burns stop file serving at once, on every path that records one.
        with_engine(&engine, {
            let store = blobs.clone();
            move |e| {
                e.set_burn_hook(Arc::new(move |ids: &[String]| store.revoke_items(ids)));
                Ok(())
            }
        })
        .await?;
        // Serve what is servable before accepting anything (and drop bytes a crash left).
        blobs::reconcile(&engine, &blobs).await?;
        let fetcher = blobs::Fetcher::new(endpoint.clone(), engine.clone(), blobs.clone());
        let router = Router::builder(endpoint)
            .accept(
                SCRIP_SYNC_ALPN,
                SyncHandler {
                    engine: engine.clone(),
                    node_id: *endpoint_id.as_bytes(),
                    in_flight: Arc::default(),
                    slots: Arc::new(Semaphore::new(MAX_INBOUND_SYNC)),
                    blobs: blobs.clone(),
                    fetcher: fetcher.clone(),
                    imported: config.imported.clone(),
                    removal_made: config.removal_made.clone(),
                },
            )
            .accept(
                iroh_blobs::ALPN,
                blobs::BlobGate::new(engine.clone(), &blobs),
            )
            .accept(
                SCRIP_PAIR_ALPN,
                PairHandler {
                    engine: engine.clone(),
                    invites: invites.clone(),
                    name: config.device_name.clone(),
                    slots: Arc::new(Semaphore::new(MAX_INBOUND_PAIR)),
                    in_flight: Arc::default(),
                    waiters: Arc::new(Semaphore::new(MAX_PAIR_WAITERS)),
                    approve: config.approve_joiner.clone(),
                    approval_timeout: config.approval_timeout,
                    pending: Arc::default(),
                    node_id: *endpoint_id.as_bytes(),
                    recently_admitted: Arc::default(),
                },
            )
            .spawn();
        Ok(Self {
            router,
            engine,
            blobs,
            fetcher,
            invites,
            config,
            known,
        })
    }

    pub fn id(&self) -> EndpointId {
        self.router.endpoint().id()
    }

    /// Dialable address: the endpoint's known addresses plus every bound socket.
    pub fn addr(&self) -> EndpointAddr {
        let endpoint = self.router.endpoint();
        let mut addr = endpoint.addr();
        for socket in endpoint.bound_sockets() {
            addr.addrs.insert(TransportAddr::Ip(socket));
        }
        addr
    }

    /// Mints a single-use invite valid for [`scrip_proto::ticket::TICKET_TTL_SECS`]. It carries
    /// this device's direct addresses and, when relays are enabled, its home relay, so pairing
    /// also works across NATs.
    pub async fn invite(&self) -> Result<PairingTicket> {
        if !self.config.offline {
            let _ = tokio::time::timeout(RELAY_WAIT, self.router.endpoint().online()).await;
        }
        let addr = self.addr();
        let addrs: Vec<String> = addr
            .ip_addrs()
            // Private LAN and loopback addresses are only useful offline; online, pairing also
            // works through the relay, and an invite may be screenshotted or shared.
            .filter(|a| invite_address_allowed(a.ip(), self.config.offline))
            .map(ToString::to_string)
            .take(scrip_proto::ticket::MAX_DIRECT_ADDRS)
            .collect();
        let relay = addr.relay_urls().next().map(ToString::to_string);
        let ticket = PairingTicket::new(*self.id().as_bytes(), now_secs(), addrs, relay)?;
        let mut invites = self
            .invites
            .lock()
            .map_err(|_| CoreError::Invalid("invite lock poisoned".into()))?;
        let now = now_secs();
        invites.retain(|t| !t.is_expired(now));
        invites.push(ticket.clone());
        Ok(ticket)
    }

    /// Joins the mesh behind `ticket`.
    ///
    /// The joiner dials first, so the inviter can derive the six-digit code; both devices then
    /// show it at the same time and ask their person. `confirm` gets the inviter's node id and
    /// the code as soon as the inviter accepts the token, and this device adopts the mesh secret
    /// (atomically with recording the inviter) only after its own person approved, the decision
    /// was sent, and the inviter's `Accept` arrived. Refused for this device's own invite, when
    /// it is already paired, and while it holds local data (which would otherwise be uploaded to
    /// the new mesh). If only the first sync fails, membership is committed and a later
    /// [`MeshNode::sync_with`] completes it.
    pub async fn join(&self, ticket: &PairingTicket, confirm: &Confirm) -> Result<SyncReport> {
        if ticket.is_expired(now_secs()) {
            return Err(CoreError::Invalid("invite has expired".into()));
        }
        if ticket.node_id == *self.id().as_bytes() {
            return Err(CoreError::Invalid(
                "cannot join this device's own invite".into(),
            ));
        }
        let (paired, has_data) =
            with_engine(&self.engine, |e| Ok((e.is_paired(), e.has_local_data()))).await?;
        if paired {
            return Err(CoreError::Invalid(
                "this device is already paired; reset it before joining another mesh".into(),
            ));
        }
        if has_data {
            return Err(CoreError::Invalid(
                "this device has local items or notes; reset it before joining a mesh so they are not shared".into(),
            ));
        }
        let inviter = iroh::PublicKey::from_bytes(&ticket.node_id).map_err(net)?;
        let mut addr = EndpointAddr::new(inviter);
        for a in ticket
            .direct_addrs
            .iter()
            .filter_map(|a| a.parse::<SocketAddr>().ok())
        {
            addr = addr.with_ip_addr(a);
        }
        if let Some(relay) = ticket
            .relay_url
            .as_deref()
            .and_then(|u| u.parse::<RelayUrl>().ok())
        {
            addr = addr.with_relay_url(relay);
        }
        self.known.add_endpoint_info(addr.clone());
        let mut attempt = 0;
        let (grant, inviter_name) = loop {
            attempt += 1;
            let result =
                tokio::time::timeout(PAIR_TIMEOUT, self.pair_exchange(&addr, ticket, confirm))
                    .await
                    .map_err(|_| CoreError::Net("pairing timed out".into()))
                    .and_then(|r| r);
            match result {
                // A rejection is final; transport trouble (e.g. a busy inviter) is retried.
                Err(CoreError::Net(_)) if attempt < PAIR_ATTEMPTS => {
                    tokio::time::sleep(self.config.pair_retry_backoff * attempt).await;
                }
                other => break other?,
            }
        };
        let inviter_hex = hex::encode(ticket.node_id);
        let inviter_name = clamp_device_name(&inviter_name);
        with_engine(&self.engine, move |e| {
            e.join_mesh(&grant, &inviter_hex, &inviter_name, now_ms())
        })
        .await?;
        // Invites minted before joining would now admit holders into this new mesh.
        if let Ok(mut invites) = self.invites.lock() {
            invites.clear();
        }
        self.sync_with(addr).await
    }

    async fn pair_exchange(
        &self,
        addr: &EndpointAddr,
        ticket: &PairingTicket,
        confirm: &Confirm,
    ) -> Result<PairReply> {
        let conn = match self
            .router
            .endpoint()
            .connect(addr.clone(), SCRIP_PAIR_ALPN)
            .await
        {
            Ok(conn) => conn,
            Err(e) => {
                // A peer that answers the first pairing ALPN is an older build: say what to do
                // instead of reporting a handshake failure it cannot act on.
                if self.speaks_older_pairing(addr).await {
                    return Err(CoreError::Invalid(
                        "the other device uses an older pairing protocol; update Scrip on the other device"
                            .into(),
                    ));
                }
                return Err(net(e));
            }
        };
        let (send, recv) = conn.open_bi().await.map_err(net)?;
        let (mut tx, mut rx) = (FrameWriter(send), FrameReader(recv));
        tx.send(&PairFrame::Request {
            token: ticket.token,
            device_name: self.config.device_name.clone(),
        })
        .await?;
        let reply = self.pair_round(&mut tx, &mut rx, ticket, confirm).await;
        tx.finish();
        conn.close(0u32.into(), b"paired");
        reply
    }

    /// The joiner's half of the exchange: the request is sent; the person is asked only once the
    /// inviter has accepted the token, so both devices show the code at the same time. Then the
    /// decision goes out and the inviter's answer comes back.
    async fn pair_round(
        &self,
        tx: &mut FrameWriter,
        rx: &mut FrameReader,
        ticket: &PairingTicket,
        confirm: &Confirm,
    ) -> Result<PairReply> {
        match rx.recv_pair_reply().await? {
            PairFrame::Proceed => {
                let prompt = PairingPrompt {
                    peer_id: hex::encode(ticket.node_id),
                    peer_name: String::new(),
                    code: pairing_code(&ticket.node_id, self.id().as_bytes(), &ticket.token),
                };
                // The inviter may refuse while our person is still deciding: its `Reject` ends
                // the question instead of being read only after the answer.
                let asking = tokio::time::timeout(
                    self.config.approval_timeout,
                    confirm(prompt, PairingReport::unused()),
                );
                tokio::pin!(asking);
                let approved = tokio::select! {
                    answered = &mut asking => answered.unwrap_or(false),
                    reply = rx.recv_pair_reply() => return early_refusal(reply?),
                };
                if !approved {
                    // Explicit, so the inviter never records this device. Its refusal is read
                    // before the connection closes, so the decision cannot be lost in flight.
                    tx.send(&PairFrame::Decision { approve: false }).await?;
                    let _ =
                        tokio::time::timeout(DECISION_REPLY_TIMEOUT, rx.recv_pair_reply()).await;
                    return Err(CoreError::Invalid("pairing declined on this device".into()));
                }
                tx.send(&PairFrame::Decision { approve: true }).await?;
                pair_reply(rx.recv_pair_reply().await?)
            }
            other => Err(CoreError::Net(format!(
                "unexpected pairing frame: {other:?}"
            ))),
        }
    }

    /// Whether `addr` answers an older pairing ALPN, which only an older build does now (the
    /// current protocol is served under [`SCRIP_PAIR_ALPN`]).
    async fn speaks_older_pairing(&self, addr: &EndpointAddr) -> bool {
        for alpn in OLDER_PAIR_ALPNS {
            let probe = self.router.endpoint().connect(addr.clone(), alpn);
            let Ok(Ok(conn)) = tokio::time::timeout(OLDER_PROTOCOL_PROBE, probe).await else {
                continue;
            };
            conn.close(0u32.into(), b"version check");
            return true;
        }
        false
    }

    /// Whether `addr` answers the first sync ALPN, which only an older build does now.
    async fn speaks_older_sync(&self, addr: &EndpointAddr) -> bool {
        for alpn in OLDER_SYNC_ALPNS {
            let probe = self.router.endpoint().connect(addr.clone(), alpn);
            let Ok(Ok(conn)) = tokio::time::timeout(OLDER_PROTOCOL_PROBE, probe).await else {
                continue;
            };
            conn.close(0u32.into(), b"version check");
            return true;
        }
        false
    }

    /// Runs one full sync with a mesh member, then applies burned files to the blob store and
    /// starts downloading missing file blobs from it in the background (see [`blobs`]); the
    /// sync never waits for file transfers.
    pub async fn sync_with(&self, addr: EndpointAddr) -> Result<SyncReport> {
        let mut attempt = 0;
        let report = loop {
            attempt += 1;
            match self.exchange(addr.clone()).await {
                // The peer may still be closing the previous sync with this device (it allows
                // one at a time per device): a sync is idempotent, so try again shortly.
                Err(CoreError::Net(message))
                    if attempt < SYNC_ATTEMPTS
                        && (message.contains("busy") || message.contains("connection lost"))
                        && !PERMANENT_REFUSALS.iter().any(|r| message.contains(r)) =>
                {
                    tokio::time::sleep(SYNC_RETRY_BACKOFF * attempt).await;
                }
                other => break other,
            }
        };
        // Even a failed exchange may have applied burns: drop their bytes either way.
        if let Err(e) = blobs::reconcile(&self.engine, &self.blobs).await {
            tracing::warn!(error = %e, "updating the file store failed");
        }
        let report = report?;
        self.fetcher.spawn_auto(addr);
        Ok(report)
    }

    /// This node's blob store.
    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// Adds a file item from `data`, named `name` (sanitized; never treated as a path).
    pub async fn add_file<S>(&self, name: &str, data: S) -> Result<Item>
    where
        S: futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Send + 'static,
    {
        blobs::add_file(&self.engine, &self.blobs, name, None, data).await
    }

    /// [`MeshNode::add_file`] credited to `author` instead of this device, optionally under a
    /// caller-chosen item id (see [`crate::Engine::add_with_id`]).
    pub async fn add_file_as<S>(
        &self,
        name: &str,
        author: &str,
        id: Option<&str>,
        data: S,
    ) -> Result<Item>
    where
        S: futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Send + 'static,
    {
        let author = Some((author.to_owned(), id.map(str::to_owned)));
        blobs::add_file(&self.engine, &self.blobs, name, author, data).await
    }

    /// Makes stored file bytes match the items this device retains: bytes of burned or expired
    /// items are dropped (and deleted from disk within [`crate::blobs::BLOB_GC_INTERVAL`]), and
    /// the set of files served is refreshed (call it after changing items directly through the
    /// engine).
    pub async fn reconcile_blobs(&self) -> Result<usize> {
        blobs::reconcile(&self.engine, &self.blobs).await
    }

    /// Makes sure the bytes of file item `item_id` are here, downloading them (up to
    /// [`crate::files::MAX_FILE_SIZE`], beyond the automatic limits) from the first reachable
    /// member that serves them.
    pub async fn fetch_file(&self, item_id: &str) -> Result<()> {
        let own = hex::encode(self.id().as_bytes());
        self.fetcher.fetch_file(item_id, &own).await
    }

    /// Downloads missing file blobs from `addr` within the automatic limits, waiting for the
    /// result (the background fetch after a sync does the same). Returns how many were stored.
    pub async fn fetch_from(&self, addr: EndpointAddr) -> Result<usize> {
        self.fetcher.auto(addr).await
    }

    /// How many times downloading file item `item_id` has failed in transfer or verification
    /// (reset by a success; local errors and lost connections do not count).
    pub fn fetch_failures(&self, item_id: &str) -> u32 {
        self.fetcher.failures(item_id)
    }

    /// Hashes with a download running or waiting (diagnostics and tests).
    pub fn fetches_in_flight(&self) -> usize {
        self.fetcher.in_flight()
    }

    /// Runs the sync exchange itself (no file transfer).
    async fn exchange(&self, addr: EndpointAddr) -> Result<SyncReport> {
        let peer = hex::encode(addr.id.as_bytes());
        let peer_id = *addr.id.as_bytes();
        let member = with_engine(&self.engine, {
            let peer = peer.clone();
            move |e| Ok(e.is_device(&peer))
        })
        .await?;
        if !member {
            return Err(CoreError::NotAMember(peer));
        }
        tokio::time::timeout(SYNC_TIMEOUT, async {
            let attempt = tokio::time::timeout(
                REACH_TIMEOUT,
                self.router
                    .endpoint()
                    .connect(addr.clone(), SCRIP_SYNC_ALPN),
            )
            .await
            .map_err(|_| CoreError::Net("peer unreachable".into()))?;
            let conn = match attempt {
                Ok(conn) => conn,
                Err(e) => {
                    // A peer that answers the first sync ALPN is an older build: say what to do
                    // instead of reporting a handshake failure it cannot act on.
                    if self.speaks_older_sync(&addr).await {
                        return Err(CoreError::Invalid(
                            "the other device uses an older sync protocol; update Scrip on the \
                             other device"
                                .into(),
                        ));
                    }
                    return Err(net(e));
                }
            };
            let (send, recv) = conn.open_bi().await.map_err(net)?;
            let ids = Pair {
                initiator: *self.router.endpoint().id().as_bytes(),
                responder: peer_id,
            };
            let report =
                initiate_sync(&self.engine, ids, FrameWriter(send), FrameReader(recv)).await;
            conn.close(0u32.into(), b"done");
            report
        })
        .await
        .map_err(|_| CoreError::Net("sync timed out".into()))?
    }

    /// Withdraws every outstanding invite: a joiner presenting one is refused from now on.
    pub fn revoke_invites(&self) {
        if let Ok(mut invites) = self.invites.lock() {
            invites.clear();
        }
    }

    /// Syncs with the member whose hex node id is `node_id`, dialling it by id: its addresses
    /// come from the invite it was paired through, the connections it made, or (online) its
    /// published address record.
    pub async fn sync_device(&self, node_id: &str) -> Result<SyncReport> {
        self.sync_with(endpoint_addr(node_id)?).await
    }

    /// Syncs with every other member at once. Returns each member's node id with its outcome;
    /// members that are offline simply fail until the next round.
    pub async fn sync_all(&self) -> Result<Vec<(String, Result<SyncReport>)>> {
        let own = hex::encode(self.id().as_bytes());
        let peers: Vec<String> = with_engine(&self.engine, |e| Ok(e.devices()))
            .await?
            .into_iter()
            .map(|d| d.node_id)
            .filter(|id| *id != own)
            .collect();
        let runs = peers.iter().map(|id| self.sync_device(id));
        let results = futures_util::future::join_all(runs).await;
        Ok(peers.into_iter().zip(results).collect())
    }

    /// Asks the other members, one at a time, to remove this device and rotate, and stops at
    /// the first that confirms: one leave makes exactly one removal record, so it never races
    /// itself into a conflict. Each attempt is bounded by [`SYNC_TIMEOUT`]; the members not
    /// asked learn from the one that removed this device. If none answers, nothing is removed
    /// (another device has to remove this one).
    pub async fn leave(&self) -> Result<LeaveReport> {
        let own = hex::encode(self.id().as_bytes());
        let peers: Vec<String> = with_engine(&self.engine, |e| Ok(e.devices()))
            .await?
            .into_iter()
            .map(|d| d.node_id)
            .filter(|id| *id != own)
            .collect();
        let mut report = LeaveReport::default();
        for peer in peers {
            if self.leave_one(&peer).await.is_ok() {
                report.notified.push(peer);
                break;
            } else {
                report.unreached.push(peer);
            }
        }
        Ok(report)
    }

    async fn leave_one(&self, node_id: &str) -> Result<()> {
        let member = with_engine(&self.engine, {
            let node_id = node_id.to_owned();
            move |e| Ok(e.is_device(&node_id))
        })
        .await?;
        if !member {
            return Err(CoreError::NotAMember(node_id.to_owned()));
        }
        let addr = endpoint_addr(node_id)?;
        let peer = hex::encode(addr.id.as_bytes());
        let peer_id = *addr.id.as_bytes();
        tokio::time::timeout(SYNC_TIMEOUT, async {
            let conn = tokio::time::timeout(
                REACH_TIMEOUT,
                self.router.endpoint().connect(addr, SCRIP_SYNC_ALPN),
            )
            .await
            .map_err(|_| CoreError::Net("peer unreachable".into()))?
            .map_err(net)?;
            let (send, recv) = conn.open_bi().await.map_err(net)?;
            let ids = Pair {
                initiator: *self.router.endpoint().id().as_bytes(),
                responder: peer_id,
            };
            let mut tx = FrameWriter(send);
            let mut rx = FrameReader(recv);
            let result = async {
                prove_as_initiator(&self.engine, ids, &mut tx, &mut rx).await?;
                tx.send_leave().await?;
                let _epoch = rx.recv_left().await?;
                Ok::<(), CoreError>(())
            }
            .await;
            tx.finish();
            conn.close(0u32.into(), b"left");
            result
        })
        .await
        .map_err(|_| CoreError::Net(format!("leaving {peer} timed out")))?
    }

    /// Stops the node: no more connections are served and the blob store is flushed (the service
    /// restarts both with a fresh identity after a reset).
    pub async fn stop(&self) -> Result<()> {
        self.router.shutdown().await.map_err(net)?;
        self.blobs.shutdown().await
    }

    pub async fn shutdown(self) -> Result<()> {
        self.stop().await
    }
}

/// Whether the inviter must turn a joiner away, given its "removed or leaving" check: only a
/// successful check that found neither admits (it fails closed).
fn refuses_joiner(check: &Result<bool>) -> bool {
    !matches!(check, Ok(false))
}

/// A refusal from the inviter, worded the same wherever it is read.
fn rejected(reason: &str) -> CoreError {
    CoreError::Invalid(format!("invite rejected: {}", clamp_device_name(reason)))
}

/// What a successful pairing reply grants, and the inviter's name.
type PairReply = (PairingGrant, String);

/// The grant and inviter name from the inviter's final `Accept`, or its refusal.
fn pair_reply(frame: PairFrame) -> Result<PairReply> {
    match frame {
        PairFrame::Accept {
            secrets,
            checkpoint,
            admissions,
            removals,
            inviter_name,
        } => Ok((
            PairingGrant {
                secrets,
                checkpoint,
                admissions,
                removals,
            },
            inviter_name,
        )),
        PairFrame::Reject { reason } => Err(rejected(&reason)),
        other => Err(CoreError::Net(format!(
            "unexpected pairing frame: {other:?}"
        ))),
    }
}

/// The only frame the inviter may send before the joiner has decided is a refusal. Anything else
/// (an early `Accept` included) would bypass this device's person not having approved yet.
fn early_refusal(frame: PairFrame) -> Result<PairReply> {
    match frame {
        PairFrame::Reject { reason } => Err(rejected(&reason)),
        _ => Err(CoreError::Net("unexpected pairing frame".into())),
    }
}

/// A dialable address for the member whose hex node id is `node_id` (addresses come from
/// address lookup).
fn endpoint_addr(node_id: &str) -> Result<EndpointAddr> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(node_id, &mut bytes)
        .map_err(|_| CoreError::Invalid("node id must be 64 hex characters".into()))?;
    let id = iroh::PublicKey::from_bytes(&bytes).map_err(net)?;
    Ok(EndpointAddr::new(id))
}

/// The endpoint ids of a sync's two sides, which every membership proof is bound to.
#[derive(Debug, Clone, Copy)]
struct Pair {
    initiator: [u8; 32],
    responder: [u8; 32],
}

fn not_same_mesh() -> CoreError {
    CoreError::NotAMember("peer could not prove it belongs to this mesh".into())
}

/// This device's mesh secrets, newest first, with each epoch's secret hash.
struct SecretSet {
    versions: Vec<(u64, MeshSecret, [u8; 32])>,
}

async fn secret_set(engine: &SharedEngine) -> Result<SecretSet> {
    let versions = with_engine(engine, |e| e.mesh_secret_versions()).await?;
    if versions.is_empty() {
        return Err(CoreError::Invalid("no mesh secret".into()));
    }
    Ok(SecretSet { versions })
}

/// One proof per secret still accepted, bound to this session's role, ids, both nonces, the
/// epoch and the hash of that epoch's secret.
fn secret_proofs(
    set: &SecretSet,
    role: SyncRole,
    ids: &Pair,
    nonce_i: &[u8; 32],
    nonce_r: &[u8; 32],
) -> Vec<SecretProof> {
    set.versions
        .iter()
        .map(|(epoch, secret, hash)| {
            let key = secret.sync_auth_key();
            SecretProof {
                epoch: *epoch,
                mac: sync_proof(
                    &key,
                    role,
                    &ids.initiator,
                    &ids.responder,
                    nonce_i,
                    nonce_r,
                    *epoch,
                    hash,
                ),
            }
        })
        .collect()
}

/// Whether any proof matches a secret this device accepts, for the session it is bound to.
fn proves_a_shared_secret(
    set: &SecretSet,
    role: SyncRole,
    ids: &Pair,
    nonce_i: &[u8; 32],
    nonce_r: &[u8; 32],
    proofs: &[SecretProof],
) -> bool {
    set.versions.iter().any(|(epoch, secret, hash)| {
        let key = secret.sync_auth_key();
        let expected = sync_proof(
            &key,
            role,
            &ids.initiator,
            &ids.responder,
            nonce_i,
            nonce_r,
            *epoch,
            hash,
        );
        proofs
            .iter()
            .any(|p| p.epoch == *epoch && verify_sync_proof(&expected, &p.mac))
    })
}

/// After the proofs, both sides hand over their signed ledger records (no secrets) and merge
/// the peer's, then send the secrets of their adopted chain, but only to a peer that is still a
/// current member once the merge is done. A removed peer (which may connect only to deliver a
/// counter-removal for the current epoch) gets an empty ledger, no secret, and the sync stops. Only a device that proved a shared secret gets this far, and secrets travel inside
/// QUIC.
async fn exchange_ledger(
    engine: &SharedEngine,
    ids: Pair,
    initiator: bool,
    tx: &mut FrameWriter,
    rx: &mut FrameReader,
) -> Result<()> {
    let peer = hex::encode(if initiator {
        ids.responder
    } else {
        ids.initiator
    });
    // A removed device that connects only to hand over its own records is told nothing.
    let (admissions, removals) = with_engine(engine, {
        let peer = peer.clone();
        move |e| {
            Ok(if e.is_device(&peer) {
                e.ledger_export()
            } else {
                (Vec::new(), Vec::new())
            })
        }
    })
    .await?;
    // Sent and read at once: both sides send first, and a ledger can exceed a stream window.
    let (_, (their_admissions, their_removals)) =
        tokio::try_join!(tx.send_ledger(admissions, removals), rx.recv_ledger())?;
    let (member, stopped, steps) = with_engine(engine, {
        let peer = peer.clone();
        move |e| {
            e.merge_ledger(&their_admissions, &their_removals)?;
            let member = e.is_device(&peer);
            let stopped = e.is_stopped();
            Ok((
                member,
                stopped,
                if member && !stopped {
                    e.rotation_chain()
                } else {
                    Vec::new()
                },
            ))
        }
    })
    .await?;
    tx.send_rotate(&steps).await?;
    let incoming = rx.recv_rotate().await?;
    if stopped {
        // The mesh removed this device: the ledger exchange could have re-admitted it, but it
        // did not, so nothing else is shared on this connection (no clips, files or secrets).
        return Err(CoreError::NotAMember(
            "this device was removed from its mesh".into(),
        ));
    }
    if !member {
        return Err(CoreError::NotAMember(peer));
    }
    with_engine(engine, move |e| e.adopt_rotation(&incoming)).await?;
    Ok(())
}

/// Proves membership as the initiator: sends the challenge, verifies the responder's proof,
/// then sends its own proof and exchanges ledgers.
async fn prove_as_initiator(
    engine: &SharedEngine,
    ids: Pair,
    tx: &mut FrameWriter,
    rx: &mut FrameReader,
) -> Result<()> {
    let set = secret_set(engine).await?;
    let nonce_i: [u8; 32] = random_bytes()?;
    tx.send(&SyncFrame::Challenge { nonce: nonce_i }).await?;
    let (nonce_r, peer_proofs) = rx.recv_proof().await?;
    if !proves_a_shared_secret(
        &set,
        SyncRole::Responder,
        &ids,
        &nonce_i,
        &nonce_r,
        &peer_proofs,
    ) {
        // Refuse before sending or applying anything to a device of another mesh.
        return Err(not_same_mesh());
    }
    let mine = secret_proofs(&set, SyncRole::Initiator, &ids, &nonce_i, &nonce_r);
    tx.send_proof(&nonce_i, &mine).await?;
    exchange_ledger(engine, ids, true, tx, rx).await
}

/// The responder's half: answers the challenge, verifies the initiator's proof, then exchanges
/// ledgers. Nothing but small handshake frames is read before a proof verifies.
async fn prove_as_responder(
    engine: &SharedEngine,
    ids: Pair,
    tx: &mut FrameWriter,
    rx: &mut FrameReader,
) -> Result<()> {
    let nonce_i = rx.recv_challenge().await?;
    let set = secret_set(engine).await?;
    let nonce_r: [u8; 32] = random_bytes()?;
    let mine = secret_proofs(&set, SyncRole::Responder, &ids, &nonce_i, &nonce_r);
    tx.send_proof(&nonce_r, &mine).await?;
    let (_, peer_proofs) = rx.recv_proof().await?;
    if !proves_a_shared_secret(
        &set,
        SyncRole::Initiator,
        &ids,
        &nonce_i,
        &nonce_r,
        &peer_proofs,
    ) {
        // Refuse before reading or applying anything from a device of another mesh.
        return Err(not_same_mesh());
    }
    exchange_ledger(engine, ids, false, tx, rx).await
}

async fn initiate_sync(
    engine: &SharedEngine,
    ids: Pair,
    mut tx: FrameWriter,
    mut rx: FrameReader,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    prove_as_initiator(engine, ids, &mut tx, &mut rx).await?;

    let (vv, burned) = with_engine(engine, |e| Ok((e.version_vector(), e.burned_ids()))).await?;
    tx.send(&SyncFrame::Hello { version_vector: vv }).await?;
    tx.send_burned(&burned).await?;

    let their_vv = rx.recv_hello().await?;
    let their_burns = Arc::new(rx.recv_burned().await?);
    report.burns_received = apply_burns(engine, &their_burns).await?;
    let updates = rx.recv_updates().await?;
    report.crdt_changed = apply_updates(engine, updates).await?;
    // Burns for items that only just arrived with these updates.
    report.burns_received += apply_burns(engine, &their_burns).await?;

    let for_them = with_engine(engine, move |e| e.updates_since(&their_vv)).await?;
    tx.send_updates(&for_them).await?;
    let want = wanted(engine).await?;
    tx.send(&SyncFrame::Want {
        item_ids: want.clone(),
    })
    .await?;

    let records = rx.recv_content(&want).await?;
    report.content_received = import_content(engine, &want, records).await?;
    let their_want = rx.recv_want().await?;
    report.content_sent = send_content(engine, &mut tx, their_want).await?;
    let digest = with_engine(engine, |e| Ok(e.state_digest())).await?;
    tx.send(&SyncFrame::Bye {
        state_digest: digest,
    })
    .await?;
    tx.finish();
    report.state_matches = rx.recv_bye().await? == digest;
    Ok(report)
}

async fn respond_sync(
    engine: &SharedEngine,
    ids: Pair,
    slots: &Arc<Semaphore>,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
    removal_made: Option<&RemovalMade>,
    mut tx: FrameWriter,
    mut rx: FrameReader,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        prove_as_responder(engine, ids, &mut tx, &mut rx),
    )
    .await
    .map_err(|_| CoreError::Net("sync handshake timed out".into()))??;
    // Only a proven member of this mesh occupies one of the sync slots (a removed device's
    // exchange already holds the one it was let in with).
    let _slot = match slot {
        Some(slot) => slot,
        None => match tokio::time::timeout(SLOT_WAIT, slots.clone().acquire_owned()).await {
            Ok(Ok(slot)) => slot,
            _ => return Err(CoreError::Net("too many inbound syncs".into())),
        },
    };

    let their_vv = match rx.recv_after_proof().await? {
        wire::AfterProof::Hello(version_vector) => version_vector,
        wire::AfterProof::Leave => {
            // The initiator is leaving the mesh: remove it and rotate, so its old secret stops
            // opening new spool envelopes. It wipes itself right after; no data exchange.
            let peer = hex::encode(ids.initiator);
            let by = hex::encode(ids.responder);
            let (epoch, record) =
                with_engine(engine, move |e| e.remove_device(&peer, &by, now_ms())).await?;
            if let Some(hook) = removal_made {
                hook(record);
            }
            tx.send_left(epoch).await?;
            tx.finish();
            return Ok(report);
        }
    };
    let their_burns = Arc::new(rx.recv_burned().await?);
    report.burns_received = apply_burns(engine, &their_burns).await?;
    let (vv, burned, for_them) = with_engine(engine, move |e| {
        Ok((
            e.version_vector(),
            e.burned_ids(),
            e.updates_since(&their_vv)?,
        ))
    })
    .await?;
    tx.send(&SyncFrame::Hello { version_vector: vv }).await?;
    tx.send_burned(&burned).await?;
    tx.send_updates(&for_them).await?;

    let updates = rx.recv_updates().await?;
    report.crdt_changed = apply_updates(engine, updates).await?;
    // Burns for items that only just arrived with these updates.
    report.burns_received += apply_burns(engine, &their_burns).await?;
    let their_want = rx.recv_want().await?;
    report.content_sent = send_content(engine, &mut tx, their_want).await?;
    let want = wanted(engine).await?;
    tx.send(&SyncFrame::Want {
        item_ids: want.clone(),
    })
    .await?;

    let records = rx.recv_content(&want).await?;
    report.content_received = import_content(engine, &want, records).await?;
    let their_digest = rx.recv_bye().await?;
    let digest = with_engine(engine, |e| Ok(e.state_digest())).await?;
    report.state_matches = their_digest == digest;
    tx.send(&SyncFrame::Bye {
        state_digest: digest,
    })
    .await?;
    tx.finish();
    Ok(report)
}

async fn apply_burns(engine: &SharedEngine, ids: &Arc<Vec<String>>) -> Result<usize> {
    let ids = ids.clone();
    with_engine(engine, move |e| e.apply_peer_burns(&ids, now_ms())).await
}

/// The ids to ask the peer for, capped at what the peer will accept.
async fn wanted(engine: &SharedEngine) -> Result<Vec<String>> {
    let mut want = with_engine(engine, |e| e.missing_content(now_ms())).await?;
    want.truncate(MAX_WANT_IDS);
    Ok(want)
}

async fn apply_updates(engine: &SharedEngine, updates: Vec<u8>) -> Result<bool> {
    if updates.is_empty() {
        return Ok(false);
    }
    with_engine(engine, move |e| e.apply_remote(&updates, now_ms())).await
}

/// Imports what arrived and records which requested ids were not actually stored (missing,
/// malformed, or failing validation), so later syncs ask for other items first.
async fn import_content(
    engine: &SharedEngine,
    requested: &[String],
    records: Vec<scrip_proto::frames::ContentWire>,
) -> Result<usize> {
    let requested = requested.to_vec();
    let records: Vec<_> = records.into_iter().filter_map(content_from_wire).collect();
    with_engine(engine, move |e| {
        let accepted: std::collections::HashSet<String> = if records.is_empty() {
            Default::default()
        } else {
            e.import_content_ids(records, now_ms())?
                .into_iter()
                .collect()
        };
        let unfulfilled: Vec<String> = requested
            .into_iter()
            .filter(|id| !accepted.contains(id))
            .collect();
        e.note_unfulfilled(&unfulfilled);
        Ok(accepted.len())
    })
    .await
}

async fn send_content(
    engine: &SharedEngine,
    tx: &mut FrameWriter,
    mut ids: Vec<String>,
) -> Result<usize> {
    ids.truncate(MAX_WANT_IDS);
    let records = with_engine(engine, move |e| {
        e.export_content(&ids, now_ms(), MAX_SYNC_CONTENT)
    })
    .await?;
    let wire: Vec<_> = records
        .into_iter()
        .filter_map(|(id, rec)| content_to_wire(&id, &rec))
        .collect();
    tx.send_content(wire).await
}

/// A content record in its wire form (shared with the spool client).
pub(crate) fn content_wire(
    item_id: &str,
    rec: &crate::model::ContentRecord,
) -> Option<scrip_proto::frames::ContentWire> {
    content_to_wire(item_id, rec)
}

/// Parses a wire content record; malformed JSON is dropped (the engine re-validates the rest).
pub(crate) fn content_record(
    w: scrip_proto::frames::ContentWire,
) -> Option<(String, crate::model::ContentRecord)> {
    content_from_wire(w)
}

/// Makes stored file bytes match the retained file items (see [`MeshNode::reconcile_blobs`]).
pub(crate) async fn reconcile_blobs(engine: &SharedEngine, store: &BlobStore) -> Result<usize> {
    blobs::reconcile(engine, store).await
}

/// Closes a connection that misbehaved or was refused, without waiting on the peer.
fn refuse(connection: &Connection, reason: &[u8]) {
    connection.close(1u32.into(), reason);
}

#[derive(Clone)]
struct SyncHandler {
    engine: SharedEngine,
    node_id: [u8; 32],
    /// Remotes with an inbound sync in progress (one at a time per remote).
    in_flight: Arc<Mutex<std::collections::HashSet<EndpointId>>>,
    slots: Arc<Semaphore>,
    blobs: BlobStore,
    /// Fetches file blobs from the peer after its sync, in the background.
    fetcher: blobs::Fetcher,
    /// Told when an inbound sync brought in new clips.
    imported: Option<Arc<tokio::sync::Notify>>,
    /// Told about removal records created by an inbound leave.
    removal_made: Option<RemovalMade>,
}

impl std::fmt::Debug for SyncHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncHandler").finish_non_exhaustive()
    }
}

impl SyncHandler {
    /// After an inbound sync: applies burned files to the blob store, then (in the background)
    /// downloads missing file blobs from the peer that just synced.
    async fn after_sync(&self, peer: EndpointId) {
        if let Err(e) = blobs::reconcile(&self.engine, &self.blobs).await {
            tracing::warn!(error = %e, "updating the file store failed");
        }
        self.fetcher.spawn_auto(EndpointAddr::new(peer));
    }
}

impl ProtocolHandler for SyncHandler {
    async fn accept(&self, connection: Connection) -> std::result::Result<(), AcceptError> {
        // Membership first, so outsiders never occupy a slot.
        let peer = hex::encode(connection.remote_id().as_bytes());
        // A device removed in the latest epoch may still prove an old secret and hand over its
        // signed records (a removal it made in that same epoch must reach this device to be
        // judged), but the exchange stops right after the ledgers: no secret, no data. Any other
        // removed device is refused at once.
        let (member, answering, leaving) = with_engine(&self.engine, {
            let peer = peer.clone();
            move |e| {
                Ok((
                    e.is_device(&peer),
                    e.may_answer_its_removal(&peer),
                    e.is_leaving(),
                ))
            }
        })
        .await
        .map_err(AcceptError::from_err)?;
        if !member && !answering {
            refuse(&connection, b"not a mesh member");
            return Err(AcceptError::from_err(CoreError::NotAMember(peer)));
        }
        if leaving {
            refuse(&connection, b"leaving the mesh");
            return Err(AcceptError::from_err(CoreError::Invalid(
                "this device is leaving its mesh".into(),
            )));
        }
        // Listed is not proven (a member can list foreign devices), so a listed device gets one
        // connection at a time, and takes a sync slot only once its proof verifies.
        let Some(_claim) = InFlight::claim(&self.in_flight, connection.remote_id()) else {
            refuse(&connection, b"busy");
            return Err(AcceptError::from_err(CoreError::Net(
                "a sync with this device is already running".into(),
            )));
        };
        // A removed device's ledger-only exchange takes a sync slot before any work is done for
        // it, so removed devices can never crowd out members.
        let answer_slot = if member {
            None
        } else {
            match tokio::time::timeout(SLOT_WAIT, self.slots.clone().acquire_owned()).await {
                Ok(Ok(slot)) => Some(slot),
                _ => {
                    refuse(&connection, b"busy");
                    return Err(AcceptError::from_err(CoreError::Net(
                        "too many inbound syncs".into(),
                    )));
                }
            }
        };
        let outcome = tokio::time::timeout(SYNC_TIMEOUT, async {
            let (send, recv) = tokio::time::timeout(HANDSHAKE_TIMEOUT, connection.accept_bi())
                .await
                .map_err(|_| CoreError::Net("sync handshake timed out".into()))?
                .map_err(net)?;
            let ids = Pair {
                initiator: *connection.remote_id().as_bytes(),
                responder: self.node_id,
            };
            respond_sync(
                &self.engine,
                ids,
                &self.slots,
                answer_slot,
                self.removal_made.as_ref(),
                FrameWriter(send),
                FrameReader(recv),
            )
            .await
        })
        .await
        .map_err(|_| CoreError::Net("sync timed out".into()))
        .and_then(|r| r);
        match outcome {
            Ok(report) => {
                if (report.crdt_changed || report.content_received > 0)
                    && let Some(imported) = &self.imported
                {
                    imported.notify_one();
                }
                // Let the peer read our last frame, but never wait on it forever.
                let _ = tokio::time::timeout(CLOSE_GRACE, connection.closed()).await;
                self.after_sync(connection.remote_id()).await;
                Ok(())
            }
            Err(e) => {
                refuse(&connection, b"sync failed");
                // The sync may have applied burns before failing: drop their bytes too.
                if let Err(e) = blobs::reconcile(&self.engine, &self.blobs).await {
                    tracing::warn!(error = %e, "updating the file store failed");
                }
                Err(AcceptError::from_err(e))
            }
        }
    }
}

/// The two people's answers to a pairing code.
enum Verdict {
    /// Both approved.
    Approved,
    /// The joining person (or its stream) declined.
    Declined,
    /// The joining device did not answer in time.
    Silent,
}

/// Reports a pairing's final outcome to the invite request. If the exchange ends without saying
/// anything, the guard reports a failure, so the request never waits forever.
struct OutcomeReport(Option<tokio::sync::oneshot::Sender<PairOutcome>>);

impl OutcomeReport {
    fn admitted(mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(PairOutcome::Admitted);
        }
    }

    fn failed(mut self, reason: &str) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(PairOutcome::Failed(reason.to_owned()));
        }
    }
}

impl Drop for OutcomeReport {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(PairOutcome::Failed(
                "the pairing ended before it finished".into(),
            ));
        }
    }
}

#[derive(Clone)]
struct PairHandler {
    engine: SharedEngine,
    invites: Invites,
    name: String,
    slots: Arc<Semaphore>,
    /// Remotes with a pairing connection in progress (one at a time per remote).
    in_flight: Arc<Mutex<std::collections::HashSet<EndpointId>>>,
    /// Bounds connections parked waiting for a slot.
    waiters: Arc<Semaphore>,
    /// Asks the person at this device to approve each joiner.
    approve: Confirm,
    /// How long this device's person has to answer the code question.
    approval_timeout: Duration,
    /// Invites (by token hash) with an approval prompt currently open.
    pending: Arc<Mutex<std::collections::HashSet<[u8; 32]>>>,
    /// This device's node id (an input to the pairing code).
    node_id: [u8; 32],
    /// Joiners admitted moments ago, so a retry after a lost `Accept` is answered again.
    recently_admitted: Arc<Mutex<Vec<Admitted>>>,
}

/// A joiner admitted recently: its id, a hash of the token it used, and when.
#[derive(Debug)]
struct Admitted {
    remote: EndpointId,
    token_hash: [u8; 32],
    at: std::time::Instant,
}

impl PairHandler {
    fn has_open_invite(&self) -> bool {
        let now = now_secs();
        self.invites
            .lock()
            .is_ok_and(|i| i.iter().any(|t| !t.is_expired(now)))
    }

    /// Whether `remote` was admitted with `token` within [`REDEEM_REPLAY`].
    fn was_just_admitted(&self, remote: EndpointId, token: &[u8; 16]) -> bool {
        let hash = *blake3::hash(token).as_bytes();
        let Ok(mut recent) = self.recently_admitted.lock() else {
            return false;
        };
        recent.retain(|a| a.at.elapsed() < REDEEM_REPLAY);
        recent
            .iter()
            .any(|a| a.remote == remote && a.token_hash == hash)
    }

    fn admitted_recently(&self, remote: EndpointId) -> bool {
        self.recently_admitted.lock().is_ok_and(|r| {
            r.iter()
                .any(|a| a.remote == remote && a.at.elapsed() < REDEEM_REPLAY)
        })
    }

    fn remember_admitted(&self, remote: EndpointId, token: &[u8; 16]) {
        if let Ok(mut recent) = self.recently_admitted.lock() {
            recent.push(Admitted {
                remote,
                token_hash: *blake3::hash(token).as_bytes(),
                at: std::time::Instant::now(),
            });
        }
    }

    /// Whether `token` matches an open invite (without consuming it).
    fn token_open(&self, token: &[u8; 16]) -> bool {
        let now = now_secs();
        self.invites.lock().is_ok_and(|i| {
            i.iter()
                .any(|t| !t.is_expired(now) && t.token_matches(token))
        })
    }

    /// Consumes the invite matching `token` if it is still valid.
    fn redeem(&self, token: &[u8; 16]) -> bool {
        let Ok(mut invites) = self.invites.lock() else {
            return false;
        };
        let now = now_secs();
        invites.retain(|t| !t.is_expired(now));
        let before = invites.len();
        invites.retain(|t| !t.token_matches(token));
        invites.len() < before
    }

    /// Asks this device's person and waits for the joiner's explicit decision at the same time.
    /// `true` only when both approve; a "no" on either side ends it without waiting for the other
    /// (a timeout counts as a "no"). `_abandoned` is dropped on return, which tells the invite
    /// request to stop waiting for this person if the joiner gave up first.
    async fn both_approved(
        &self,
        rx: &mut FrameReader,
        prompt: PairingPrompt,
        report: PairingReport,
        _abandoned: tokio::sync::oneshot::Sender<()>,
    ) -> Verdict {
        let asking = tokio::time::timeout(self.approval_timeout, (self.approve)(prompt, report));
        let deciding = tokio::time::timeout(self.approval_timeout, rx.recv_pair());
        tokio::pin!(asking);
        tokio::pin!(deciding);
        let mut local: Option<bool> = None;
        let mut joiner: Option<bool> = None;
        while local.is_none() || joiner.is_none() {
            tokio::select! {
                answered = &mut asking, if local.is_none() => {
                    local = Some(matches!(answered, Ok(true)));
                }
                decided = &mut deciding, if joiner.is_none() => {
                    joiner = Some(matches!(
                        decided,
                        Ok(Ok(PairFrame::Decision { approve: true }))
                    ));
                }
            }
            if local == Some(false) || joiner == Some(false) {
                break;
            }
        }
        match (local, joiner) {
            (Some(true), Some(true)) => Verdict::Approved,
            (Some(true), Some(false)) => Verdict::Declined,
            (Some(true), None) => Verdict::Silent,
            // This device's person declined or did not answer: the request already ends there.
            _ => Verdict::Declined,
        }
    }
}

impl std::fmt::Debug for PairHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairHandler")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl ProtocolHandler for PairHandler {
    async fn accept(&self, connection: Connection) -> std::result::Result<(), AcceptError> {
        let remote = connection.remote_id();
        // Without an outstanding invite there is nothing to pair with: refuse before reading.
        if !self.has_open_invite() && !self.admitted_recently(remote) {
            refuse(&connection, b"no open invite");
            return Err(AcceptError::from_err(CoreError::Invalid(
                "pairing refused".into(),
            )));
        }
        let Some(_claim) = InFlight::claim(&self.in_flight, remote) else {
            refuse(&connection, b"pairing already in progress");
            return Err(AcceptError::from_err(CoreError::Invalid(
                "pairing refused".into(),
            )));
        };
        let Ok(_waiting) = self.waiters.clone().try_acquire_owned() else {
            refuse(&connection, b"busy");
            return Err(AcceptError::from_err(CoreError::Invalid(
                "pairing refused".into(),
            )));
        };
        let joiner_bytes = *remote.as_bytes();
        let joiner = hex::encode(joiner_bytes);
        let outcome = async {
            // The request must arrive promptly, and a wrong token is turned away before any
            // scarce slot is taken, so anonymous connections cannot block a real joiner.
            let (mut tx, mut rx, frame) = tokio::time::timeout(PAIR_REQUEST_TIMEOUT, async {
                let (send, recv) = connection.accept_bi().await.map_err(net)?;
                let mut rx = FrameReader(recv);
                let frame = rx.recv_pair().await?;
                Ok::<_, CoreError>((FrameWriter(send), rx, frame))
            })
            .await
            .map_err(|_| CoreError::Net("pairing request timed out".into()))??;
            let PairFrame::Request { token, device_name } = frame else {
                return Err(CoreError::Net("unexpected pairing frame".into()));
            };
            // A removed device must leave (which wipes it and gives it a new id) rather than
            // pair back in under the id the mesh revoked: it would be a half-member that could
            // still read the current spool mailbox.
            // Fail closed: a device that cannot check its ledger admits no one.
            let check = with_engine(&self.engine, {
                let joiner = joiner.clone();
                move |e| Ok((e.is_revoked(&joiner), e.is_leaving() || e.is_stopped()))
            })
            .await;
            let check = match check {
                Ok((revoked, false)) => Ok(revoked),
                Ok((_, true)) => {
                    tx.send(&PairFrame::Reject {
                        reason: "the other device is leaving the mesh".into(),
                    })
                    .await?;
                    tx.finish();
                    return Ok(false);
                }
                Err(e) => {
                    tx.send(&PairFrame::Reject {
                        reason: "the other device could not check its membership".into(),
                    })
                    .await?;
                    tx.finish();
                    return Err(e);
                }
            };
            if refuses_joiner(&check) {
                tx.send(&PairFrame::Reject {
                    reason: "this device was removed; leave it and pair again".into(),
                })
                .await?;
                tx.finish();
                return Ok(false);
            }
            let replay = self.was_just_admitted(remote, &token);
            if !replay && !self.token_open(&token) {
                tx.send(&PairFrame::Reject {
                    reason: "invalid or expired invite".into(),
                })
                .await?;
                tx.finish();
                return Ok(false);
            }
            let mut outcome: Option<tokio::sync::oneshot::Sender<PairOutcome>> = None;
            if !replay {
                // One pending approval per invite: a second device presenting the same code while
                // a prompt is open is refused at once instead of stacking prompts.
                let Some(_pending) = PendingApproval::claim(&self.pending, &token) else {
                    tx.send(&PairFrame::Reject {
                        reason: "another device is already pairing with this invite".into(),
                    })
                    .await?;
                    tx.finish();
                    return Ok(false);
                };
                // The joiner needs to know the token was accepted before it asks its person, so
                // both devices show the code at the same time.
                tx.send(&PairFrame::Proceed).await?;
                let prompt = PairingPrompt {
                    peer_id: joiner.clone(),
                    peer_name: clamp_device_name(&device_name),
                    code: pairing_code(&self.node_id, &joiner_bytes, &token),
                };
                // A person must approve, after checking the code matches the joining device, and
                // the joiner must say it approved too. No scarce slot is held while they decide.
                let (abandoned, abandoned_rx) = tokio::sync::oneshot::channel();
                let (result, result_rx) = tokio::sync::oneshot::channel();
                let verdict = self
                    .both_approved(
                        &mut rx,
                        prompt,
                        PairingReport {
                            abandoned: abandoned_rx,
                            outcome: result_rx,
                        },
                        abandoned,
                    )
                    .await;
                outcome = Some(result);
                if !matches!(verdict, Verdict::Approved) {
                    if let Some(tx) = outcome.take() {
                        let answer = match verdict {
                            Verdict::Declined => PairOutcome::JoinerDeclined,
                            _ => PairOutcome::Failed(
                                "the other device did not answer in time".into(),
                            ),
                        };
                        let _ = tx.send(answer);
                    }
                    tx.send(&PairFrame::Reject {
                        reason: "pairing was not approved".into(),
                    })
                    .await?;
                    tx.finish();
                    return Ok(false);
                }
                if !self.redeem(&token) {
                    if let Some(tx) = outcome.take() {
                        let _ =
                            tx.send(PairOutcome::Failed("the invite was no longer valid".into()));
                    }
                    tx.send(&PairFrame::Reject {
                        reason: "the invite is no longer valid".into(),
                    })
                    .await?;
                    tx.finish();
                    return Ok(false);
                }
            } else {
                // A retry after a lost reply: this device was admitted already, so this person
                // need not be asked again, but the joiner still confirms its own approval.
                tx.send(&PairFrame::Proceed).await?;
                let decision = tokio::time::timeout(self.approval_timeout, rx.recv_pair()).await;
                if !matches!(decision, Ok(Ok(PairFrame::Decision { approve: true }))) {
                    tx.send(&PairFrame::Reject {
                        reason: "pairing was not approved".into(),
                    })
                    .await?;
                    tx.finish();
                    return Ok(false);
                }
            }
            // From here on a person approved: the outcome goes back to the invite request.
            let report = OutcomeReport(outcome);
            // The slot bounds concurrent admissions (database writes and the secret handover).
            let Ok(Ok(_slot)) =
                tokio::time::timeout(SLOT_WAIT, self.slots.clone().acquire_owned()).await
            else {
                report.failed("pairing is busy; try again");
                return Err(CoreError::Net("pairing slots busy".into()));
            };
            let grant = match with_engine(&self.engine, move |e| {
                if !replay {
                    e.admit(&joiner, &device_name, now_ms())?;
                }
                e.pairing_grant(Some(&joiner))
            })
            .await
            {
                Ok(grant) => grant,
                Err(e) => {
                    report.failed("the device could not record the join");
                    return Err(e);
                }
            };
            if !replay {
                self.remember_admitted(remote, &token);
            }
            // Admitting is the point of no return: even if the reply is lost, this device is a
            // member and the joiner's retry (which `remember_admitted` allows) completes it.
            report.admitted();
            tx.send(&PairFrame::Accept {
                secrets: grant.secrets,
                checkpoint: grant.checkpoint,
                admissions: grant.admissions,
                removals: grant.removals,
                inviter_name: self.name.clone(),
            })
            .await?;
            tx.finish();
            Ok(true)
        };
        let outcome = tokio::time::timeout(PAIR_TIMEOUT, outcome)
            .await
            .map_err(|_| CoreError::Net("pairing timed out".into()))
            .and_then(|r| r);
        match outcome {
            // A reply was sent: give the joiner a moment to read it.
            Ok(accepted) => {
                let _ = tokio::time::timeout(CLOSE_GRACE, connection.closed()).await;
                if accepted {
                    Ok(())
                } else {
                    Err(AcceptError::from_err(CoreError::Invalid(
                        "pairing refused".into(),
                    )))
                }
            }
            Err(e) => {
                refuse(&connection, b"pairing failed");
                Err(AcceptError::from_err(e))
            }
        }
    }
}

/// RAII claim on an invite's single open approval prompt.
struct PendingApproval {
    set: Arc<Mutex<std::collections::HashSet<[u8; 32]>>>,
    key: [u8; 32],
}

impl PendingApproval {
    fn claim(
        set: &Arc<Mutex<std::collections::HashSet<[u8; 32]>>>,
        token: &[u8; 16],
    ) -> Option<Self> {
        let key = *blake3::hash(token).as_bytes();
        let inserted = set.lock().ok()?.insert(key);
        inserted.then(|| Self {
            set: set.clone(),
            key,
        })
    }
}

impl Drop for PendingApproval {
    fn drop(&mut self) {
        if let Ok(mut set) = self.set.lock() {
            set.remove(&self.key);
        }
    }
}

/// RAII claim on a remote's single in-progress connection (pairing or inbound sync).
struct InFlight {
    set: Arc<Mutex<std::collections::HashSet<EndpointId>>>,
    remote: EndpointId,
}

impl InFlight {
    fn claim(
        set: &Arc<Mutex<std::collections::HashSet<EndpointId>>>,
        remote: EndpointId,
    ) -> Option<Self> {
        let inserted = set.lock().ok()?.insert(remote);
        inserted.then(|| Self {
            set: set.clone(),
            remote,
        })
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Ok(mut set) = self.set.lock() {
            set.remove(&self.remote);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handler() -> Result<PairHandler> {
        Ok(PairHandler {
            engine: Arc::new(Mutex::new(Engine::in_memory("t")?)),
            invites: Arc::default(),
            name: "t".into(),
            slots: Arc::new(Semaphore::new(1)),
            in_flight: Arc::default(),
            waiters: Arc::new(Semaphore::new(1)),
            recently_admitted: Arc::default(),
            approve: approve_all(),
            approval_timeout: APPROVAL_TIMEOUT,
            pending: Arc::default(),
            node_id: [0; 32],
        })
    }

    #[test]
    fn the_removed_device_check_fails_closed() {
        assert!(!refuses_joiner(&Ok(false)));
        assert!(refuses_joiner(&Ok(true)));
        assert!(refuses_joiner(&Err(CoreError::Invalid(
            "database locked".into()
        ))));
    }

    #[test]
    fn reaching_an_offline_peer_gets_a_short_budget() {
        assert!(REACH_TIMEOUT <= Duration::from_secs(6));
        assert!(REACH_TIMEOUT >= Duration::from_secs(5));
        assert!(REACH_TIMEOUT < SYNC_TIMEOUT);
        assert!(CONNECT_TIMEOUT >= REACH_TIMEOUT);
    }

    fn ip(text: &str) -> std::net::IpAddr {
        text.parse()
            .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
    }

    #[test]
    fn invites_keep_private_addresses_only_when_offline() {
        let private = [
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.10",
            "100.64.0.1",
            "100.127.255.254",
            "fc00::1",
            "fd12:3456::1",
            "127.0.0.1",
            "::1",
        ];
        for text in private {
            let addr = ip(text);
            assert!(invite_address_allowed(addr, true), "offline {text}");
            assert!(!invite_address_allowed(addr, false), "online {text}");
        }
        for text in [
            "8.8.8.8",
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "2001:db8::1",
        ] {
            let addr = ip(text);
            assert!(invite_address_allowed(addr, true), "offline {text}");
            assert!(invite_address_allowed(addr, false), "online {text}");
        }
        // Link-local and unspecified addresses are never useful, even offline.
        for text in ["fe80::1", "::", "0.0.0.0"] {
            let addr = ip(text);
            assert!(!invite_address_allowed(addr, true), "offline {text}");
            assert!(!invite_address_allowed(addr, false), "online {text}");
        }
        // An IPv4-mapped private address is still private.
        assert!(invite_address_allowed(ip("::ffff:192.168.0.1"), true));
        assert!(!invite_address_allowed(ip("::ffff:192.168.0.1"), false));
    }

    #[test]
    fn accepted_joiner_may_replay_only_its_own_token() -> Result<()> {
        let h = handler()?;
        let joiner = SecretKey::from_bytes(&[1; 32]).public();
        let other = SecretKey::from_bytes(&[2; 32]).public();
        assert!(!h.admitted_recently(joiner));
        h.remember_admitted(joiner, &[9; 16]);
        assert!(h.admitted_recently(joiner));
        assert!(h.was_just_admitted(joiner, &[9; 16]));
        assert!(!h.was_just_admitted(joiner, &[8; 16]));
        assert!(!h.was_just_admitted(other, &[9; 16]));
        Ok(())
    }

    #[test]
    fn in_flight_claim_is_exclusive_and_released_on_drop() {
        let set: Arc<Mutex<std::collections::HashSet<EndpointId>>> = Arc::default();
        let remote = SecretKey::from_bytes(&[3; 32]).public();
        let first = InFlight::claim(&set, remote);
        assert!(first.is_some());
        assert!(InFlight::claim(&set, remote).is_none());
        drop(first);
        assert!(InFlight::claim(&set, remote).is_some());
    }
}
