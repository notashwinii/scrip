//! The device service: one engine plus its mesh node, driven by [`Request`]s.
//!
//! [`Service`] is the in-process form (mobile apps embed it directly). On desktop, `scripd`
//! owns the one [`Service`] for a data directory and serves it to the `scrip` CLI over a local
//! Unix socket ([`ipc`]), so a single process ever touches the database.
//!
//! File items carry their bytes as a stream, not inside a [`Request`]: in process, call
//! [`Service::add_file`], [`Service::open_file`] or [`Service::save_file`]; over the socket,
//! [`Request::AddFile`] and [`Request::ReadFile`] are followed (or answered) by the raw bytes
//! (see [`ipc`]). Neither side ever hands the daemon a path to open or write, so the daemon
//! never touches the person's files directly.
//!
//! Pairing needs a person: [`Prompter`] carries the invite text out to them and asks them to
//! confirm the six-digit code. An inviting device approves joiners only while an
//! [`Request::Invite`] is running, so a leaked invite is useless once nobody is waiting on it.
//! The request reports success only once the exchange admitted the joining device; a decline
//! (on either side) ends it with an error and withdraws the invitation.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod clipboard_watch;
mod guest;
#[cfg(unix)]
pub mod ipc;

pub use guest::GuestPullReport;

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use bytes::Bytes;
use futures_util::Stream;
use iroh_blobs::api::blobs::BlobReader;

use crate::blobs::BlobStore;
use crate::clipboard::{self, ClipboardStatus, Recent};
use crate::engine::{BLOB_DIR, DB_FILE, Engine, now_ms};
use crate::error::{CoreError, Result};
use crate::files::OutputFile;
use crate::guest::GuestRoomView;
use crate::model::{BlobRef, Item, ItemKind, NewItem};
use crate::net::{
    APPROVAL_TIMEOUT, Confirm, MeshNode, NetConfig, PAIR_RETRY_BACKOFF, PairOutcome, PairingPrompt,
    PairingReport, SharedEngine, with_engine,
};
use crate::spool::Spool;
use scrip_proto::ticket::{PairingTicket, TICKET_TTL_SECS};

/// How long an invite request waits for the joining device's answer after this person approved.
/// A little longer than the exchange's own [`crate::net::PAIR_TIMEOUT`], so its report (including
/// its timeout) reaches this request first.
const INVITE_OUTCOME_TIMEOUT: Duration = Duration::from_secs(190);

/// How long a restart spends asking the other devices to remove this one when it finds a leave
/// that was interrupted, before it wipes anyway.
const RESUMED_LEAVE_BUDGET: Duration = Duration::from_secs(30);

/// One operation on the service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// This device's identity and mesh summary.
    Status,
    /// Adds a clip: a lone http(s) URL becomes a link, anything else text.
    Add { text: String },
    /// The feed, newest first, optionally filtered by a search query and by kind (the filter
    /// applies before the limit, so `limit: 1` finds the newest item of those kinds).
    List {
        limit: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kinds: Option<Vec<ItemKind>>,
    },
    /// One item, by full id or a unique suffix of it.
    Get { id: String },
    /// Burns an item on every device: its content is destroyed everywhere.
    Burn { id: String },
    /// Pins or unpins an item (pinned items do not expire).
    Pin { id: String, pinned: bool },
    /// The shared scratchpad.
    Pad,
    /// Replaces the shared scratchpad. With `base` (the text the editor started from), it is
    /// refused with [`crate::engine::PAD_CHANGED`] if the scratchpad no longer reads `base`, so
    /// an edit merged from another device in the meantime is never silently undone. Without
    /// it (the CLI), the text replaces whatever is there.
    SetPad {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    /// The devices in this mesh.
    Devices,
    /// Removes another device from the mesh and rotates the mesh secret (the removed device
    /// keeps what it already has, but can no longer sync, read new spool drops or authenticate).
    RemoveDevice { device: String },
    /// Dismisses the warning about a contested removal (a later one shows again).
    DismissRemovalConflict,
    /// Leaves the mesh: asks the other devices to remove this one (best effort), then wipes this
    /// device's clips, files and keys and starts a fresh, unpaired identity.
    Leave,
    /// Syncs with every other device now, and drains and pushes the mesh's spool.
    Sync,
    /// Sets the mesh-wide Blind Spool URL for every device (`None` turns the spool off).
    SetSpool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// Mints an invite, hands it to the [`Prompter`], and waits for one device to join.
    Invite,
    /// Joins the mesh behind an invite (after the person confirms the code).
    Join { ticket: String },
    /// Adds a file item named `name` (sanitized, never a path). Over the socket the file's
    /// bytes follow the request line; in process use [`Service::add_file`].
    AddFile { name: String },
    /// A file item's bytes, by full id or unique suffix, fetched from another device first if
    /// they are not here. Over the socket the bytes precede the reply; in process use
    /// [`Service::open_file`].
    ReadFile { id: String },
    /// Creates a guest room living `ttl_secs` on `spool` (default: the mesh's spool) whose link
    /// points at the guest page `web` (default [`crate::guest::DEFAULT_GUEST_WEB`]), and puts
    /// `texts` in it.
    GuestCreate {
        ttl_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spool: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        web: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        texts: Vec<String>,
    },
    /// Puts a file named `name` into guest room `room`. Over the socket its bytes follow the
    /// request line (like [`Request::AddFile`]); in process use [`Service::guest_add_file`].
    GuestAddFile { room: String, name: String },
    /// This device's open guest rooms.
    GuestRooms,
    /// Imports what guests put in room `room` (every open room when absent) into the feed.
    GuestPull {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        room: Option<String>,
    },
    /// Closes a guest room: deletes its items, leaves a closing marker, and keeps deleting
    /// what link holders add until the key is forgotten.
    GuestClose { room: String },
    /// This device's clipboard watching setting and whether a watcher is running.
    Clipboard,
    /// Turns clipboard watching on or off on this device only.
    SetClipboard { enabled: bool },
    /// Turns the notification shown when an incoming clip is put on the clipboard on or off on
    /// this device only.
    SetClipboardNotify { enabled: bool },
}

/// What a [`Request`] returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Status(Status),
    Item {
        item: Item,
    },
    Items {
        items: Vec<Item>,
        /// Ids of listed file items whose bytes are not on this device yet.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        not_here: Vec<String>,
    },
    Pad {
        text: String,
    },
    Devices {
        devices: Vec<DeviceView>,
    },
    /// A device was removed and the mesh secret rotated; `unreached` devices learn later.
    Removed {
        node_id: String,
        name: String,
        /// The new mesh-secret key epoch.
        epoch: u64,
        /// Remaining devices reached now (they got the removal and the new secret).
        reached: usize,
        /// Remaining devices that were offline now.
        unreached: Vec<String>,
    },
    /// This device left and was wiped; `unreached` devices still list it until a later sync.
    Left {
        notified: Vec<String>,
        unreached: Vec<String>,
    },
    Synced {
        results: Vec<SyncOutcome>,
        /// What the spool round did, when the mesh has a spool.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spool: Option<SpoolOutcome>,
    },
    /// The joining device was admitted and is now adopting the mesh and syncing.
    Approved {
        peer_id: String,
        peer_name: String,
    },
    /// This device joined a mesh. `synced` is false when the first sync did not complete; the
    /// background sync finishes it.
    Joined {
        inviter_id: String,
        synced: bool,
    },
    /// A guest room (just created, or with an item added).
    GuestRoom {
        room: GuestRoomView,
    },
    GuestRooms {
        rooms: Vec<GuestRoomView>,
    },
    GuestPulled {
        report: GuestPullReport,
    },
    GuestClosed {
        room: String,
        /// Envelopes deleted from the spool.
        deleted: usize,
        /// Until when (unix seconds) this device keeps deleting what link holders add.
        forget_at: u64,
    },
    /// This device's clipboard watching setting and watcher state.
    Clipboard {
        status: ClipboardStatus,
    },
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub node_id: String,
    pub name: String,
    pub paired: bool,
    pub devices: usize,
    pub items: usize,
    /// The mesh's spool URL, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spool: Option<String>,
    /// A removal was contested (a device being removed tried to remove another in the same
    /// epoch) and the person has not dismissed it yet ([`Request::DismissRemovalConflict`]).
    /// A removed device's counter-removal never wins; a mutual removal removes both devices.
    #[serde(default)]
    pub removal_conflict: bool,
    /// The last spool round's outcome since this service started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spool_last: Option<SpoolOutcome>,
}

/// One round with the mesh's spool: drain, then push (or, when every member was reached
/// directly, just record the outbox as delivered).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpoolOutcome {
    pub url: String,
    /// Envelopes uploaded.
    pub sent: usize,
    /// Envelopes from other devices applied.
    pub applied: usize,
    /// Envelopes refused (unreadable, badly signed, stale, or signed by a non-member).
    pub rejected: usize,
    /// Envelopes still waiting for history or metadata this device lacks.
    #[serde(default)]
    pub pending: usize,
    /// Envelopes that failed in this round (download or storage) and are retried later.
    #[serde(default)]
    pub failed: usize,
    /// When the round ended (ms since the epoch).
    pub at_ms: i64,
    /// Why the drain or push failed, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceView {
    pub node_id: String,
    pub name: String,
    pub this_device: bool,
}

/// The outcome of syncing with one device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOutcome {
    pub node_id: String,
    pub name: String,
    /// `None` on success, else why the device could not be synced (often: it is offline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub received: usize,
    pub sent: usize,
}

/// Reaches the person using the service while pairing.
pub trait Prompter: Send {
    /// Shows a freshly minted invite to pass to the joining device.
    fn ticket(&mut self, ticket: &str) -> impl Future<Output = Result<()>> + Send;
    /// Asks whether the other device shows the same code; `true` only on explicit approval.
    fn confirm(&mut self, prompt: &PairingPrompt) -> impl Future<Output = bool> + Send;
    /// The person approved here; the joining device's answer is still pending. Lets the person
    /// see that this device is waiting for the other one, rather than a stale code question.
    fn waiting(&mut self, _peer_name: &str) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// Resolves once the person has gone (e.g. the CLI was interrupted); pending forever if
    /// that cannot be observed.
    fn closed(&mut self) -> impl Future<Output = ()> + Send;
}

/// A prompter for requests that never pair: shows nothing and approves nothing.
pub struct NoPrompts;

impl Prompter for NoPrompts {
    async fn ticket(&mut self, _ticket: &str) -> Result<()> {
        Ok(())
    }

    async fn confirm(&mut self, _prompt: &PairingPrompt) -> bool {
        false
    }

    async fn closed(&mut self) {
        std::future::pending::<()>().await;
    }
}

#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub data_dir: PathBuf,
    pub device_name: String,
    /// No relays or address lookup: direct addresses only (tests, offline LAN).
    pub offline: bool,
    pub bind: SocketAddr,
}

/// A question for the inviting device's person, with the report the exchange fills in.
type InviteAsk = (PairingPrompt, oneshot::Sender<bool>, PairingReport);

/// A question for the joining device's person.
type JoinAsk = (PairingPrompt, oneshot::Sender<bool>);

/// The invite session currently allowed to approve joiners, if any.
#[derive(Default)]
struct Approver {
    session: Mutex<Option<(u64, mpsc::Sender<InviteAsk>)>>,
    next: std::sync::atomic::AtomicU64,
}

impl Approver {
    fn open(&self) -> (u64, mpsc::Receiver<InviteAsk>) {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(1);
        // A newer invite replaces an older one still waiting.
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, tx));
        (id, rx)
    }

    /// Ends session `id`; `false` if a newer session had already replaced it.
    fn close(&self, id: u64) -> bool {
        let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if session.as_ref().is_some_and(|(open, _)| *open == id) {
            *session = None;
            return true;
        }
        false
    }

    fn current(&self) -> Option<mpsc::Sender<InviteAsk>> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, tx)| tx.clone())
    }
}

/// Closes an invite session, and withdraws its invite, however its request ends.
struct SessionGuard<'a> {
    approver: &'a Approver,
    node: Arc<MeshNode>,
    session: u64,
    /// Set once a joiner is approved: it still has to redeem the invite, which also uses it up.
    approved: bool,
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if self.approver.close(self.session) && !self.approved {
            self.node.revoke_invites();
        }
    }
}

/// A confirm callback that forwards each prompt into `tx` and waits for the answer. The joining
/// device has no invite request to report to, so the report is dropped.
fn forwarding_confirm(tx: mpsc::Sender<JoinAsk>) -> Confirm {
    Arc::new(move |prompt, _report| {
        let tx = tx.clone();
        Box::pin(async move { ask(&tx, prompt).await })
    })
}

async fn ask(tx: &mpsc::Sender<JoinAsk>, prompt: PairingPrompt) -> bool {
    let (answer, reply) = oneshot::channel();
    if tx.send((prompt, answer)).await.is_err() {
        return false;
    }
    reply.await.unwrap_or(false)
}

/// Asks the inviting device's person and hands the exchange the channels that report what
/// became of the pairing.
async fn ask_invite(
    tx: &mpsc::Sender<InviteAsk>,
    prompt: PairingPrompt,
    report: PairingReport,
) -> bool {
    let (answer, reply) = oneshot::channel();
    if tx.send((prompt, answer, report)).await.is_err() {
        return false;
    }
    reply.await.unwrap_or(false)
}

pub struct Service {
    engine: SharedEngine,
    /// The running mesh node. Taken out while a leave wipes and restarts it.
    node: Mutex<Option<Arc<MeshNode>>>,
    /// How the node was started, so a leave can start a fresh one with a new identity.
    data_dir: PathBuf,
    bind: SocketAddr,
    /// This device's name, which is also the author recorded on clips it creates.
    device_name: String,
    /// Signalled when a sync round or an inbound sync may have brought in new clips.
    imports: Arc<Notify>,
    approver: Arc<Approver>,
    /// Makes opening a session, withdrawing older invites and minting the new one atomic with
    /// respect to other invites, so the invite shown is always the one that is live.
    invite_setup: tokio::sync::Mutex<()>,
    changed: Arc<Notify>,
    /// The spool client for the mesh's current spool URL (rebuilt when it changes).
    spool: tokio::sync::Mutex<Option<Arc<Spool>>>,
    /// One spool round at a time.
    spool_round: tokio::sync::Mutex<()>,
    /// Offline/test mode: a plain-http loopback spool URL from another device is honoured.
    offline: bool,
    /// The last spool round's outcome.
    spool_last: Mutex<Option<SpoolOutcome>>,
    /// One guest-room operation at a time (they rewrite the stored room list).
    guest: tokio::sync::Mutex<()>,
    /// One sync round at a time, so a removal's round and a background round never overlap.
    sync_lock: tokio::sync::Mutex<()>,
    /// Set while a leave wipes local data; new requests are refused until it finishes.
    leaving: std::sync::atomic::AtomicBool,
    /// Clipboard watching: the current status, a listener for toggles, and recently added or
    /// shown content whose copy must not come back as a new clip.
    clipboard: Mutex<ClipboardStatus>,
    clipboard_wake: watch::Sender<bool>,
    clipboard_recent: Mutex<Recent>,
    /// Held for the service's lifetime: one owner per data directory.
    #[cfg(unix)]
    _lock: std::fs::File,
}

impl Service {
    /// Opens the data directory (refusing one another live service owns) and starts the mesh
    /// node.
    pub async fn start(config: ServiceConfig) -> Result<Self> {
        let dir = config.data_dir.clone();
        #[cfg(unix)]
        let lock = tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || lock_data_dir(&dir)
        })
        .await
        .map_err(|e| CoreError::Invalid(e.to_string()))??;
        let device_name = config.device_name.clone();
        let name = device_name.clone();
        let engine = tokio::task::spawn_blocking(move || Engine::open(&dir, name))
            .await
            .map_err(|e| CoreError::Invalid(e.to_string()))??;
        // A leave that was interrupted is resumed once the node runs (below): it still asks a
        // member to remove this device before wiping.
        let resume_leave = engine.is_leaving();
        let clipboard_enabled = engine.clipboard_watch()?;
        let clipboard_notify = engine.clipboard_notify()?;
        let clipboard_detail = if clipboard_enabled {
            clipboard::unavailable_reason()
        } else {
            None
        };
        let (clipboard_wake, _) = watch::channel(clipboard_enabled);
        let blobs = BlobStore::open(&config.data_dir.join(BLOB_DIR)).await?;
        let engine: SharedEngine = Arc::new(Mutex::new(engine));
        let approver = Arc::new(Approver::default());
        let imports: Arc<Notify> = Arc::default();
        let changed: Arc<Notify> = Arc::default();
        let node = spawn_node(
            engine.clone(),
            blobs,
            &config.device_name,
            config.offline,
            config.bind,
            approver.clone(),
            imports.clone(),
            changed.clone(),
        )
        .await?;
        let service = Self {
            engine,
            node: Mutex::new(Some(Arc::new(node))),
            data_dir: config.data_dir.clone(),
            bind: config.bind,
            device_name,
            imports,
            approver,
            invite_setup: tokio::sync::Mutex::new(()),
            changed,
            spool: tokio::sync::Mutex::new(None),
            spool_round: tokio::sync::Mutex::new(()),
            offline: config.offline,
            spool_last: Mutex::new(None),
            guest: tokio::sync::Mutex::new(()),
            sync_lock: tokio::sync::Mutex::new(()),
            leaving: std::sync::atomic::AtomicBool::new(false),
            clipboard: Mutex::new(ClipboardStatus::idle(
                clipboard_enabled,
                clipboard_notify,
                clipboard_detail,
            )),
            clipboard_wake,
            clipboard_recent: Mutex::new(Recent::default()),
            #[cfg(unix)]
            _lock: lock,
        };
        if resume_leave {
            tracing::warn!("finishing an interrupted leave");
            service
                .leaving
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let resumed = service.leave_inner(Some(RESUMED_LEAVE_BUDGET)).await;
            service
                .leaving
                .store(false, std::sync::atomic::Ordering::SeqCst);
            resumed?;
        }
        Ok(service)
    }

    /// The running node, or an error while a leave restarts it.
    fn node(&self) -> Result<Arc<MeshNode>> {
        self.node
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                CoreError::Invalid("this device is leaving its mesh; try again in a moment".into())
            })
    }

    /// Spawns a node with the configuration this service was started with.
    async fn spawn_fresh_node(&self, blobs: BlobStore) -> Result<MeshNode> {
        spawn_node(
            self.engine.clone(),
            blobs,
            &self.device_name,
            self.offline,
            self.bind,
            self.approver.clone(),
            self.imports.clone(),
            self.changed.clone(),
        )
        .await
    }

    /// Signalled whenever local data changes, so a background loop can sync soon.
    pub fn changed(&self) -> Arc<Notify> {
        self.changed.clone()
    }

    /// Signalled after a sync round or an inbound sync, so the incoming clipboard direction can
    /// look for clips that just arrived.
    pub fn imports(&self) -> Arc<Notify> {
        self.imports.clone()
    }

    /// This device's name, which is also the author recorded on clips it creates.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub async fn is_paired(&self) -> Result<bool> {
        with_engine(&self.engine, |e| Ok(e.is_paired())).await
    }

    pub async fn handle<P: Prompter>(
        &self,
        request: Request,
        prompter: &mut P,
    ) -> Result<Response> {
        if self.leaving.load(std::sync::atomic::Ordering::SeqCst)
            && !matches!(request, Request::Status)
        {
            return Err(CoreError::Invalid(
                "this device is leaving its mesh; try again in a moment".into(),
            ));
        }
        let now = now_ms();
        match request {
            Request::Status => self.status().await.map(Response::Status),
            Request::Add { text } => {
                let item = self.add_text_clip(text).await?;
                Ok(Response::Item { item })
            }
            Request::List {
                limit,
                query,
                kinds,
            } => {
                let node = self.node()?;
                let items = with_engine(&self.engine, move |e| match kinds {
                    Some(kinds) => e.feed_kinds(now, query.as_deref(), &kinds, limit),
                    None => e.feed(now, query.as_deref(), limit, 0),
                })
                .await?;
                let mut not_here = Vec::new();
                for item in &items {
                    let blob = item.content.as_ref().and_then(|c| c.blob.as_ref());
                    if let Some(blob) = blob
                        && !node.blobs().has(blob).await?
                    {
                        not_here.push(item.id.clone());
                    }
                    self.note_item_content(item);
                }
                Ok(Response::Items { items, not_here })
            }
            Request::Get { id } => {
                let id = self.resolve(&id).await?;
                let item = with_engine(&self.engine, move |e| e.item(&id)).await?;
                self.note_item_content(&item);
                Ok(Response::Item { item })
            }
            Request::Burn { id } => {
                let id = self.resolve(&id).await?;
                with_engine(&self.engine, move |e| e.burn(&id)).await?;
                // The item is burned either way; a failure here is retried by `maintain`.
                if let Err(e) = self.node()?.reconcile_blobs().await {
                    tracing::warn!(error = %e, "dropping a burned file's bytes failed");
                }
                self.changed.notify_one();
                Ok(Response::Done)
            }
            Request::Pin { id, pinned } => {
                let id = self.resolve(&id).await?;
                with_engine(&self.engine, move |e| e.set_pinned(&id, pinned)).await?;
                // Pinning changes how long the file is served and kept.
                if let Err(e) = self.node()?.reconcile_blobs().await {
                    tracing::warn!(error = %e, "updating the file store failed");
                }
                self.changed.notify_one();
                Ok(Response::Done)
            }
            Request::Pad => {
                let text = with_engine(&self.engine, |e| Ok(e.scratchpad())).await?;
                Ok(Response::Pad { text })
            }
            Request::SetPad { text, base } => {
                with_engine(&self.engine, move |e| {
                    e.set_scratchpad_from(base.as_deref(), &text)
                })
                .await?;
                self.changed.notify_one();
                Ok(Response::Done)
            }
            Request::Devices => Ok(Response::Devices {
                devices: self.devices().await?,
            }),
            Request::RemoveDevice { device } => self.remove_device(&device).await,
            Request::DismissRemovalConflict => {
                with_engine(&self.engine, |e| e.dismiss_removal_conflict()).await?;
                Ok(Response::Done)
            }
            Request::Leave => self.leave().await,
            Request::Sync => {
                let (results, spool) = self.sync_round().await?;
                Ok(Response::Synced { results, spool })
            }
            Request::SetSpool { url } => {
                with_engine(&self.engine, move |e| e.set_spool_url(url.as_deref())).await?;
                self.changed.notify_one();
                Ok(Response::Done)
            }
            Request::Invite => self.invite(prompter).await,
            Request::Join { ticket } => self.join(&ticket, prompter).await,
            Request::GuestCreate {
                ttl_secs,
                spool,
                web,
                texts,
            } => self.guest_create(ttl_secs, spool, web, texts).await,
            Request::GuestRooms => self.guest_list().await,
            Request::GuestPull { room } => self.guest_pull(room).await,
            Request::GuestClose { room } => self.guest_close(&room).await,
            Request::Clipboard => Ok(Response::Clipboard {
                status: self.clipboard_status(),
            }),
            Request::SetClipboard { enabled } => self
                .set_clipboard(enabled)
                .await
                .map(|status| Response::Clipboard { status }),
            Request::SetClipboardNotify { enabled } => self
                .set_clipboard_notify(enabled)
                .await
                .map(|status| Response::Clipboard { status }),
            Request::AddFile { .. } | Request::ReadFile { .. } | Request::GuestAddFile { .. } => {
                Err(CoreError::Invalid(
                    "file requests carry their bytes as a stream; use add_file, open_file or \
                     guest_add_file"
                        .into(),
                ))
            }
        }
    }

    /// Adds a file item named `name` (sanitized; its MIME type is guessed from the extension)
    /// with the bytes `data` yields, streamed into the blob store (at most
    /// [`crate::files::MAX_FILE_SIZE`]). An error from `data` aborts the import.
    pub async fn add_file<S>(&self, name: &str, data: S) -> Result<Item>
    where
        S: Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    {
        let item = self.node()?.add_file(name, data).await?;
        self.note_item_content(&item);
        self.changed.notify_one();
        Ok(item)
    }

    /// Adds text the way `scrip add` does: a lone http(s) URL becomes a link, anything else
    /// text.
    pub async fn add_text_clip(&self, text: String) -> Result<Item> {
        let new = new_item(&text)?;
        let now = now_ms();
        let item = with_engine(&self.engine, move |e| e.add(new, now)).await?;
        self.note_item_content(&item);
        self.changed.notify_one();
        Ok(item)
    }

    /// Adds a file item whose bytes are already in memory (a clipboard image).
    pub async fn add_file_from_bytes(&self, name: &str, data: Vec<u8>) -> Result<Item> {
        let stream = futures_util::stream::once(async move { Ok(Bytes::from(data)) });
        self.add_file(name, stream).await
    }

    /// Whether `hash` is content Scrip added or showed recently (see [`Recent`]).
    pub fn clipboard_seen_recently(&self, hash: &str) -> bool {
        self.clipboard_recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(hash, Instant::now())
    }

    /// Remembers clipboard content by hash, so copying it back is not a new clip.
    pub fn note_clipboard_hash(&self, hash: String) {
        self.clipboard_recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hash, Instant::now());
    }

    /// The newest clips, for deciding what to put on the clipboard. Unlike [`Request::List`], it
    /// does not mark their content as recently shown to the outgoing watcher.
    pub async fn incoming_items(&self, limit: u32) -> Result<Vec<Item>> {
        let now = now_ms();
        with_engine(&self.engine, move |e| e.feed(now, None, limit, 0)).await
    }

    /// The clip this device last put on the clipboard from another device, if any.
    pub async fn last_pasted_clip(&self) -> Result<Option<String>> {
        with_engine(&self.engine, |e| e.clipboard_pasted()).await
    }

    /// Remembers the clip this device last put on the clipboard from another device.
    pub async fn set_last_pasted_clip(&self, id: Option<&str>) -> Result<()> {
        let id = id.map(str::to_owned);
        with_engine(&self.engine, move |e| e.set_clipboard_pasted(id.as_deref())).await
    }

    /// An image clip's bytes, downloading them from another device first if they are not here
    /// yet. Gives up after [`crate::clipboard_incoming::IMAGE_FETCH_TIMEOUT`] or when the stored
    /// bytes do not match the clip's size.
    pub async fn clipboard_image(&self, id: &str, blob: &BlobRef) -> Result<Option<Vec<u8>>> {
        use tokio::io::AsyncReadExt;

        if clipboard::image_too_large(blob.size) {
            return Ok(None);
        }
        let node = self.node()?;
        if !node.blobs().has(blob).await? {
            match tokio::time::timeout(
                crate::clipboard_incoming::IMAGE_FETCH_TIMEOUT,
                node.fetch_file(id),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::debug!(error = %e, "fetching an image clip failed");
                    return Ok(None);
                }
                Err(_) => return Ok(None),
            }
        }
        let reader = node.blobs().reader(blob).await?;
        let mut bytes = Vec::new();
        let mut limited = reader.take(blob.size.saturating_add(1));
        limited.read_to_end(&mut bytes).await?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != blob.size {
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    /// Remembers an item's content by hash: it is already in the mesh, so a clipboard copy of it
    /// (from the app, `scrip paste | wl-copy`, or `scrip get`) must not echo back as a clip.
    fn note_item_content(&self, item: &Item) {
        let Some(content) = item.content.as_ref() else {
            return;
        };
        let hash = match item.kind {
            ItemKind::Text => content
                .inline_text
                .as_deref()
                .map(|t| clipboard::content_hash(t.as_bytes())),
            ItemKind::Link => content
                .raw_url
                .as_deref()
                .map(|u| clipboard::content_hash(u.as_bytes())),
            ItemKind::File => content.blob.as_ref().map(|b| b.hash.clone()),
        };
        if let Some(hash) = hash {
            self.note_clipboard_hash(hash);
        }
    }

    /// This device's clipboard watching setting and watcher state.
    pub fn clipboard_status(&self) -> ClipboardStatus {
        self.clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Turns clipboard watching on or off, taking effect at once.
    pub async fn set_clipboard(&self, enabled: bool) -> Result<ClipboardStatus> {
        if enabled && !clipboard::platform_supported() {
            return Err(CoreError::Invalid(
                "clipboard sync is only available on Linux and macOS".into(),
            ));
        }
        with_engine(&self.engine, move |e| e.set_clipboard_watch(enabled)).await?;
        let detail = if enabled {
            clipboard::unavailable_reason()
        } else {
            None
        };
        let notify = self.clipboard_notify_enabled();
        let status = ClipboardStatus::idle(enabled, notify, detail);
        *self.clipboard.lock().unwrap_or_else(|e| e.into_inner()) = status.clone();
        // A watcher that is already running picks this up and stops or starts.
        let _ = self.clipboard_wake.send(enabled);
        Ok(status)
    }

    /// Whether arrivals show a desktop notification on this device.
    pub fn clipboard_notify_enabled(&self) -> bool {
        self.clipboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notify
    }

    /// Turns arrival notifications on or off on this device only, taking effect at once.
    pub async fn set_clipboard_notify(&self, enabled: bool) -> Result<ClipboardStatus> {
        with_engine(&self.engine, move |e| e.set_clipboard_notify(enabled)).await?;
        let mut status = self.clipboard.lock().unwrap_or_else(|e| e.into_inner());
        status.notify = enabled;
        Ok(status.clone())
    }

    /// Records whether the watcher is running, and why not when it is not.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn set_clipboard_runtime(&self, active: bool, detail: Option<String>) {
        let mut status = self.clipboard.lock().unwrap_or_else(|e| e.into_inner());
        status.active = active && status.enabled;
        status.supported = clipboard::platform_supported();
        status.detail = if status.enabled && !status.active {
            detail
        } else {
            None
        };
    }

    /// A file item (by full id or unique suffix) and a reader for its bytes, downloading them
    /// from another device first if they are not here yet.
    pub async fn open_file(&self, reference: &str) -> Result<(Item, BlobRef, BlobReader)> {
        let id = self.resolve(reference).await?;
        let item = with_engine(&self.engine, {
            let id = id.clone();
            move |e| e.item(&id)
        })
        .await?;
        if item.kind != ItemKind::File {
            return Err(CoreError::Invalid(format!(
                "this is a {} item, not a file",
                item.kind.as_str()
            )));
        }
        let blob = item
            .content
            .as_ref()
            .and_then(|c| c.blob.clone())
            .ok_or_else(|| {
                CoreError::Invalid(
                    "this file's details have not arrived yet; run `scrip sync`".into(),
                )
            })?;
        let node = self.node()?;
        if !node.blobs().has(&blob).await? {
            node.fetch_file(&id).await?;
        }
        let reader = node.blobs().reader(&blob).await?;
        Ok((item, blob, reader))
    }

    /// Saves a file item into `dir` under its (sanitized) name; an existing file is replaced
    /// only with `overwrite`. Returns the path written.
    pub async fn save_file(&self, reference: &str, dir: &Path, overwrite: bool) -> Result<PathBuf> {
        let (item, blob, mut reader) = self.open_file(reference).await?;
        let name = item
            .content
            .and_then(|c| c.title)
            .unwrap_or_else(|| "file".into());
        let mut output = OutputFile::create(dir, &name)?;
        let mut out = tokio::fs::File::from_std(output.file()?.try_clone()?);
        let copied = tokio::io::copy(&mut reader, &mut out).await?;
        if copied != blob.size {
            return Err(CoreError::Blob("the stored file is incomplete".into()));
        }
        tokio::io::AsyncWriteExt::flush(&mut out).await?;
        drop(out);
        tokio::task::spawn_blocking(move || output.commit(overwrite))
            .await
            .map_err(|e| CoreError::Invalid(e.to_string()))?
    }

    /// Periodic housekeeping: destroys content past its retention (see
    /// [`Engine::collect_garbage`]) and drops the bytes of files no longer retained.
    pub async fn maintain(&self) -> Result<()> {
        with_engine(&self.engine, |e| e.collect_garbage(now_ms())).await?;
        self.node()?.reconcile_blobs().await?;
        // Best effort: a bad room list or an unreachable spool must not stop the rest.
        if let Err(e) = self.sweep_guest_rooms().await {
            tracing::warn!(error = %e, "guest room housekeeping failed");
        }
        self.announce_notices().await;
        Ok(())
    }

    /// Syncs with every other device; each outcome says whether that device was reached.
    pub async fn sync_now(&self) -> Result<Vec<SyncOutcome>> {
        let names: std::collections::HashMap<String, String> = self
            .devices()
            .await?
            .into_iter()
            .map(|d| (d.node_id, d.name))
            .collect();
        let node = self.node()?;
        Ok(node
            .sync_all()
            .await?
            .into_iter()
            .map(|(node_id, result)| {
                let name = names.get(&node_id).cloned().unwrap_or_default();
                match result {
                    Ok(r) => SyncOutcome {
                        node_id,
                        name,
                        error: None,
                        received: r.content_received + r.burns_received,
                        sent: r.content_sent,
                    },
                    Err(e) => SyncOutcome {
                        node_id,
                        name,
                        error: Some(e.to_string()),
                        received: 0,
                        sent: 0,
                    },
                }
            })
            .collect())
    }

    /// Delivers the due old-epoch spool notices (persisted by the engine, so a restart keeps
    /// them). Best effort: a mesh without a spool keeps them until one is set or they expire.
    async fn announce_notices(&self) {
        match self.spool_client().await {
            Ok(Some(spool)) => {
                spool.announce_due(&self.engine).await;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %e, "could not open the spool for old-epoch notices");
            }
        }
    }

    /// A full round: drains the mesh's spool (when it has one), syncs with every other device,
    /// then pushes what some unreached device may lack to the spool. When every device was
    /// reached, nothing is uploaded and the outbox is recorded as delivered.
    pub async fn sync_round(&self) -> Result<(Vec<SyncOutcome>, Option<SpoolOutcome>)> {
        // A removal round and a background round never overlap.
        let _one_round = self.sync_lock.lock().await;
        let result = self.sync_round_inner().await;
        // Whatever arrived is stored now; the incoming clipboard direction may have work to do.
        self.imports.notify_one();
        result
    }

    async fn sync_round_inner(&self) -> Result<(Vec<SyncOutcome>, Option<SpoolOutcome>)> {
        let node = self.node()?;
        let spool = if self.is_paired().await? {
            self.spool_client().await?
        } else {
            None
        };
        let Some(spool) = spool else {
            return Ok((self.sync_now().await?, None));
        };
        let _round = self.spool_round.lock().await;
        let mut outcome = SpoolOutcome {
            url: spool.url().as_str().to_owned(),
            ..SpoolOutcome::default()
        };
        let mut errors = Vec::new();
        match spool.drain(&self.engine, node.blobs()).await {
            Ok(r) => {
                outcome.applied = r.applied;
                // Only fresh refusals: cached non-member skips are not news.
                outcome.rejected = r.rejected + r.not_member;
                outcome.pending = r.pending;
                outcome.failed = r.failed;
                if r.applied > 0 {
                    self.changed.notify_one();
                }
            }
            Err(e) => errors.push(format!("drain: {e}")),
        }
        let pending = spool.pending(&self.engine).await;
        let results = self.sync_now().await?;
        let everyone = !results.is_empty() && results.iter().all(|r| r.error.is_none());
        match pending {
            Ok(pending) if everyone => {
                if let Err(e) = spool.mark_delivered(&self.engine, pending).await {
                    errors.push(format!("outbox: {e}"));
                }
            }
            Ok(_) if results.is_empty() => {}
            // Reuse the outbox computed above instead of building it a second time.
            Ok(pending) => match spool
                .push_pending(&self.engine, node.blobs(), pending)
                .await
            {
                Ok(r) => outcome.sent = r.envelopes,
                Err(e) => errors.push(format!("push: {e}")),
            },
            Err(_) => match spool.push(&self.engine, node.blobs()).await {
                Ok(r) => outcome.sent = r.envelopes,
                Err(e) => errors.push(format!("push: {e}")),
            },
        }
        if !errors.is_empty() {
            outcome.error = Some(errors.join("; "));
        }
        outcome.at_ms = now_ms();
        *self.spool_last.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome.clone());
        self.announce_notices().await;
        Ok((results, Some(outcome)))
    }

    /// The spool client for the mesh's current spool URL, if one is set.
    async fn spool_client(&self) -> Result<Option<Arc<Spool>>> {
        let offline = self.offline;
        let url = with_engine(&self.engine, move |e| Ok(e.spool_url(offline))).await?;
        let mut current = self.spool.lock().await;
        let Some(url) = url else {
            *current = None;
            return Ok(None);
        };
        if let Some(spool) = current.as_ref()
            && *spool.url() == url
        {
            return Ok(Some(spool.clone()));
        }
        let spool = Arc::new(Spool::new(url)?);
        *current = Some(spool.clone());
        Ok(Some(spool))
    }

    pub async fn shutdown(self) -> Result<()> {
        let node = self.node.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(node) = node {
            node.stop().await?;
        }
        // Compact the CRDT update log on a clean shutdown so the next open starts from a
        // snapshot. A crash before this simply replays the log.
        with_engine(&self.engine, |e| e.checkpoint()).await
    }

    async fn status(&self) -> Result<Status> {
        let node = self.node()?;
        let node_id = hex::encode(node.id().as_bytes());
        let id = node_id.clone();
        let offline = self.offline;
        let spool_last = self
            .spool_last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        with_engine(&self.engine, move |e| {
            let devices = e.devices();
            let name = devices
                .iter()
                .find(|d| d.node_id == id)
                .map(|d| d.name.clone())
                .unwrap_or_default();
            Ok(Status {
                node_id: id,
                name,
                paired: e.is_paired(),
                devices: devices.len(),
                items: e.visible_count(now_ms())?,
                spool: e.spool_url(offline).map(|u| u.as_str().to_owned()),
                spool_last,
                removal_conflict: e.has_removal_conflict(),
            })
        })
        .await
    }

    async fn devices(&self) -> Result<Vec<DeviceView>> {
        let own = hex::encode(self.node()?.id().as_bytes());
        let mut devices: Vec<DeviceView> = with_engine(&self.engine, |e| Ok(e.devices()))
            .await?
            .into_iter()
            .map(|d| DeviceView {
                this_device: d.node_id == own,
                node_id: d.node_id,
                name: d.name,
            })
            .collect();
        devices.sort_by(|a, b| (!a.this_device, &a.name).cmp(&(!b.this_device, &b.name)));
        Ok(devices)
    }

    /// Removes another device and rotates the mesh secret. `device` is a full node id, a unique
    /// id suffix, or a device name. The removal is recorded in the CRDT and every remaining
    /// device that can be reached now gets the new secret over its authenticated sync connection;
    /// unreached ones get both at their next sync with any remaining device.
    async fn remove_device(&self, device: &str) -> Result<Response> {
        let _one_round = self.sync_lock.lock().await;
        let node = self.node()?;
        let own = hex::encode(node.id().as_bytes());
        let found = resolve_device_reference(device, &self.devices().await?)?;
        if found.this_device {
            return Err(CoreError::Invalid(
                "use `scrip leave` to remove this device from the mesh".into(),
            ));
        }
        let (id, name) = (found.node_id, found.name);
        let (epoch, _record) = with_engine(&self.engine, {
            let (id, own) = (id.clone(), own);
            move |e| e.remove_device(&id, &own, now_ms())
        })
        .await?;
        // Deliver the removal and the new secret to everyone still here, now.
        let mut reached = 0usize;
        let mut unreached = Vec::new();
        for (peer, result) in node.sync_all().await? {
            match result {
                Ok(_) => reached += 1,
                Err(e) => {
                    tracing::info!(device = %peer, error = %e, "a member did not get the removal yet");
                    unreached.push(peer);
                }
            }
        }
        self.announce_notices().await;
        self.changed.notify_one();
        Ok(Response::Removed {
            node_id: id,
            name,
            epoch,
            reached,
            unreached,
        })
    }

    /// Leaves the mesh: asks the other devices to remove this one, then wipes every clip, file
    /// and key here and starts again with a fresh, unpaired identity. Remaining devices keep the
    /// clips they already have.
    async fn leave(&self) -> Result<Response> {
        let _one_round = self.sync_lock.lock().await;
        self.leaving
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let result = self.leave_inner(None).await;
        self.leaving
            .store(false, std::sync::atomic::Ordering::SeqCst);
        result
    }

    /// Leaves, or (with a `budget`) finishes a leave that a restart found interrupted: a member
    /// is still asked to remove this device first, within the budget, then this device wipes.
    async fn leave_inner(&self, budget: Option<Duration>) -> Result<Response> {
        let paired = self.is_paired().await?;
        if !paired && budget.is_none() {
            return Err(CoreError::Invalid("this device is not in a mesh".into()));
        }
        // Recorded before anything is destroyed, so a crash half-way is resumed on next start:
        // the keys are still here, so it can still ask a member before wiping.
        with_engine(&self.engine, |e| e.mark_leaving()).await?;
        let node = self
            .node
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| CoreError::Invalid("this device is already leaving".into()))?;
        // No one may pair in through this device while it leaves.
        node.revoke_invites();
        // One member removes this device; the rest learn from it. If none answers, this device
        // is wiped anyway and another device has to remove it.
        let asking = async {
            if !paired {
                return Ok(crate::net::LeaveReport::default());
            }
            match budget {
                Some(budget) => tokio::time::timeout(budget, node.leave())
                    .await
                    .unwrap_or_else(|_| Ok(crate::net::LeaveReport::default())),
                None => node.leave().await,
            }
        };
        let report = match asking.await {
            Ok(report) => report,
            Err(e) => {
                tracing::warn!(error = %e, "asking the other devices to remove this one failed");
                crate::net::LeaveReport::default()
            }
        };
        let outcome = async {
            node.stop().await?;
            // Shred first: a failure leaves the persisted flag for the next start.
            let blob_dir = self.data_dir.join(BLOB_DIR);
            tokio::task::spawn_blocking(move || crate::blobs::shred_dir(&blob_dir))
                .await
                .map_err(|e| CoreError::Invalid(e.to_string()))??;
            with_engine(&self.engine, |e| e.reset_to_unpaired()).await?;
            let blobs = BlobStore::open(&self.data_dir.join(BLOB_DIR)).await?;
            let fresh = self.spawn_fresh_node(blobs).await?;
            *self.node.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(fresh));
            Ok::<(), CoreError>(())
        }
        .await;
        if let Err(e) = outcome {
            tracing::error!(error = %e, "leaving did not finish; recovering the service");
            if let Ok(blobs) = BlobStore::open(&self.data_dir.join(BLOB_DIR)).await
                && let Ok(fresh) = self.spawn_fresh_node(blobs).await
            {
                *self.node.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(fresh));
            }
            return Err(e);
        }
        *self.spool.lock().await = None;
        *self.spool_last.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.clipboard_wake.send(false);
        // The wiped meta table holds no settings: back to the defaults (sync off, notify on).
        *self.clipboard.lock().unwrap_or_else(|e| e.into_inner()) =
            ClipboardStatus::idle(false, true, None);
        *self
            .clipboard_recent
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Recent::default();
        self.changed.notify_one();
        Ok(Response::Left {
            notified: report.notified,
            unreached: report.unreached,
        })
    }

    /// A full item id, or the one feed item whose id ends with `reference`.
    async fn resolve(&self, reference: &str) -> Result<String> {
        let reference = reference.trim().to_ascii_lowercase();
        if crate::doc::is_item_id(&reference) {
            return Ok(reference);
        }
        let ids = with_engine(&self.engine, |e| e.visible_ids(now_ms())).await?;
        resolve_reference(&reference, &ids)
    }

    async fn invite<P: Prompter>(&self, prompter: &mut P) -> Result<Response> {
        // Only the invite shown now is ever honoured: older ones (abandoned, screenshotted) are
        // withdrawn, and this one is withdrawn as soon as this request ends.
        // Open the session first, so an older request ending now cannot withdraw this invite.
        let setup = self.invite_setup.lock().await;
        let node = self.node()?;
        let (session, mut asks) = self.approver.open();
        let mut guard = SessionGuard {
            approver: &self.approver,
            node: node.clone(),
            session,
            approved: false,
        };
        node.revoke_invites();
        let ticket = node.invite().await?;
        drop(setup);
        prompter.ticket(&ticket.encode()?).await?;
        let wait = Duration::from_secs(TICKET_TTL_SECS);
        let (prompt, answer, report) = tokio::select! {
            asked = tokio::time::timeout(wait, asks.recv()) => match asked {
                Ok(Some(ask)) => ask,
                Ok(None) => return Err(CoreError::Invalid(
                    "a newer invite replaced this one".into(),
                )),
                Err(_) => return Err(CoreError::Invalid(
                    "the invite expired before a device used it".into(),
                )),
            },
            () = prompter.closed() => return Err(CoreError::Invalid("invite cancelled".into())),
        };
        let PairingReport { abandoned, outcome } = report;
        // The exchange may give up on this question (the joiner declined, or stopped waiting)
        // while the person is still deciding: stop asking as soon as it does.
        let approved = tokio::select! {
            approved = prompter.confirm(&prompt) => approved,
            _ = abandoned => {
                return Err(CoreError::Invalid("the other device stopped waiting".into()));
            }
        };
        if answer.send(approved).is_err() {
            return Err(CoreError::Invalid(
                "the joining device stopped waiting; run `scrip invite` again".into(),
            ));
        }
        if !approved {
            return Err(CoreError::Invalid("pairing declined on this device".into()));
        }
        prompter.waiting(&prompt.peer_name).await;
        // Only an admitted joiner may end this request successfully: a decline after the code
        // matched must not look like a join, and it withdraws the invitation (the guard below
        // revokes it unless `approved` is set).
        match tokio::time::timeout(INVITE_OUTCOME_TIMEOUT, outcome).await {
            Ok(Ok(PairOutcome::Admitted)) => {}
            Ok(Ok(PairOutcome::JoinerDeclined)) => {
                return Err(CoreError::Invalid("the other device declined".into()));
            }
            Ok(Ok(PairOutcome::Failed(reason))) => {
                return Err(CoreError::Invalid(reason));
            }
            Ok(Err(_)) => {
                return Err(CoreError::Invalid(
                    "the pairing ended before it finished".into(),
                ));
            }
            Err(_) => {
                return Err(CoreError::Invalid(
                    "timed out waiting for the other device".into(),
                ));
            }
        }
        guard.approved = true;
        Ok(Response::Approved {
            peer_id: prompt.peer_id,
            peer_name: prompt.peer_name,
        })
    }

    async fn join<P: Prompter>(&self, ticket: &str, prompter: &mut P) -> Result<Response> {
        let ticket = PairingTicket::decode(ticket.trim())?;
        let inviter_id = hex::encode(ticket.node_id);
        let (tx, mut asks) = mpsc::channel::<JoinAsk>(1);
        let confirm = forwarding_confirm(tx);
        let node = self.node()?;
        let joining = node.join(&ticket, &confirm);
        tokio::pin!(joining);
        let result = loop {
            let (prompt, answer) = tokio::select! {
                result = &mut joining => break result,
                Some(ask) = asks.recv() => ask,
            };
            // The inviter may refuse (or the exchange may time out) while this person is still
            // deciding. Poll the exchange alongside the question, so a refusal ends the question
            // promptly instead of waiting for an answer that no longer matters.
            let approved = tokio::select! {
                approved = prompter.confirm(&prompt) => approved,
                result = &mut joining => {
                    let _ = answer.send(false);
                    break result;
                }
            };
            let _ = answer.send(approved);
        };
        let synced = match result {
            Ok(_) => true,
            // Membership was committed and only the first sync failed: the device has joined,
            // and the background sync completes the transfer.
            Err(e) if self.is_paired().await.unwrap_or(false) => {
                tracing::warn!(error = %e, "joined, but the first sync did not complete");
                false
            }
            Err(e) => return Err(e),
        };
        self.changed.notify_one();
        self.imports.notify_one();
        Ok(Response::Joined { inviter_id, synced })
    }
}

/// Starts a mesh node for `engine`, serving pairing, sync and blobs with the approval prompts the
/// service forwards.
#[allow(clippy::too_many_arguments)]
async fn spawn_node(
    engine: SharedEngine,
    blobs: BlobStore,
    device_name: &str,
    offline: bool,
    bind: SocketAddr,
    approver: Arc<Approver>,
    imports: Arc<Notify>,
    changed: Arc<Notify>,
) -> Result<MeshNode> {
    let approve_joiner: Confirm = Arc::new(move |prompt, report| {
        let session = approver.current();
        Box::pin(async move {
            match session {
                Some(tx) => ask_invite(&tx, prompt, report).await,
                None => false,
            }
        })
    });
    // A device left through this one: pass the new secret on to the others soon (the engine
    // already queued the old-epoch spool notice).
    let removal_made: crate::net::RemovalMade = Arc::new(move |_record| changed.notify_one());
    MeshNode::spawn(
        engine,
        blobs,
        NetConfig {
            device_name: device_name.to_owned(),
            offline,
            bind,
            approve_joiner,
            pair_retry_backoff: PAIR_RETRY_BACKOFF,
            approval_timeout: APPROVAL_TIMEOUT,
            imported: Some(imports),
            removal_made: Some(removal_made),
        },
    )
    .await
}

/// A lone http(s) URL becomes a link; anything else is text.
fn new_item(text: &str) -> Result<NewItem> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Invalid("nothing to add".into()));
    }
    let lone_url = !trimmed.contains(char::is_whitespace)
        && url::Url::parse(trimmed).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    Ok(if lone_url {
        NewItem::Link {
            url: trimmed.to_owned(),
            title: None,
        }
    } else {
        NewItem::Text {
            text: text.to_owned(),
        }
    })
}

/// The device `reference` names: its full node id, the one device whose id ends with it (at
/// least 4 characters), or its exact name (case-insensitive). Ambiguous names are refused.
pub fn resolve_device_reference(reference: &str, devices: &[DeviceView]) -> Result<DeviceView> {
    let needle = reference.trim();
    if needle.is_empty() {
        return Err(CoreError::Invalid("name a device or give its id".into()));
    }
    let lower = needle.to_ascii_lowercase();
    if let Some(found) = devices
        .iter()
        .find(|d| d.node_id.eq_ignore_ascii_case(&lower))
    {
        return Ok(found.clone());
    }
    let suffix = lower.len() >= 4 && lower.bytes().all(|b| b.is_ascii_hexdigit());
    if suffix {
        let matches: Vec<&DeviceView> = devices
            .iter()
            .filter(|d| d.node_id.to_ascii_lowercase().ends_with(&lower))
            .collect();
        match matches.as_slice() {
            [only] => return Ok((*only).clone()),
            [] => {}
            _ => {
                return Err(CoreError::Invalid(format!(
                    "{needle} matches several devices; use more characters"
                )));
            }
        }
    }
    let matches: Vec<&DeviceView> = devices
        .iter()
        .filter(|d| d.name.eq_ignore_ascii_case(needle))
        .collect();
    match matches.as_slice() {
        [only] => Ok((*only).clone()),
        [] => Err(CoreError::Invalid(format!("no device matches {needle}"))),
        _ => Err(CoreError::Invalid(format!(
            "{needle} names several devices; use the device id"
        ))),
    }
}

/// The one id ending with `reference` (at least 4 characters, to keep references deliberate).
fn resolve_reference(reference: &str, ids: &[String]) -> Result<String> {
    if reference.len() < 4 {
        return Err(CoreError::Invalid(
            "item reference must be at least 4 characters".into(),
        ));
    }
    let mut matches = ids.iter().filter(|id| id.ends_with(reference));
    match (matches.next(), matches.next()) {
        (Some(id), None) => Ok(id.clone()),
        (None, _) => Err(CoreError::Invalid(format!("no item matches {reference}"))),
        (Some(_), Some(_)) => Err(CoreError::Invalid(format!(
            "{reference} matches several items; use more characters"
        ))),
    }
}

/// Creates the data directory (0700) and takes an exclusive lock on it, so two services never
/// own one database (each keeps state in memory that a second writer would silently corrupt).
#[cfg(unix)]
fn lock_data_dir(dir: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(dir.join(format!("{DB_FILE}-lock")))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
        |_| CoreError::Invalid("another scrip service is already using this data directory".into()),
    )?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_urls_become_links_and_everything_else_text() -> Result<()> {
        assert!(matches!(
            new_item("  https://example.com/a?b=c \n")?,
            NewItem::Link { url, .. } if url == "https://example.com/a?b=c"
        ));
        assert!(matches!(
            new_item("see https://example.com")?,
            NewItem::Text { .. }
        ));
        assert!(matches!(
            new_item("ftp://example.com")?,
            NewItem::Text { .. }
        ));
        assert!(matches!(
            new_item("line one\nline two")?,
            NewItem::Text { text } if text == "line one\nline two"
        ));
        assert!(new_item(" \n\t").is_err());
        Ok(())
    }

    #[test]
    fn device_references_resolve_by_id_name_or_suffix() -> Result<()> {
        let laptop = format!("{}cafe", "ab".repeat(30));
        let tablet = format!("{}cafe", "cd".repeat(30));
        let devices = vec![
            DeviceView {
                node_id: laptop.clone(),
                name: "laptop".into(),
                this_device: true,
            },
            DeviceView {
                node_id: tablet.clone(),
                name: "beef".into(),
                this_device: false,
            },
        ];
        assert!(resolve_device_reference("laptop", &devices)?.this_device);
        // A name wins over an id suffix that happens to read the same.
        assert_eq!(resolve_device_reference("beef", &devices)?.node_id, tablet);
        assert_eq!(resolve_device_reference(&tablet, &devices)?.name, "beef");
        assert_eq!(
            resolve_device_reference(&tablet[tablet.len() - 6..], &devices)?.node_id,
            tablet
        );
        assert!(resolve_device_reference("  ", &devices).is_err());
        assert!(resolve_device_reference("printer", &devices).is_err());
        assert!(
            resolve_device_reference("cafe", &devices).is_err(),
            "ambiguous suffix"
        );
        Ok(())
    }

    #[test]
    fn references_resolve_by_unique_suffix() -> Result<()> {
        let ids = vec![
            "0190a1b2-0000-7000-8000-00000000aaaa".to_owned(),
            "0190a1b2-0000-7000-8000-00000000baaa".to_owned(),
        ];
        assert_eq!(resolve_reference("baaa", &ids)?, ids[1]);
        assert_eq!(resolve_reference("aaaa", &ids)?, ids[0]);
        assert_eq!(resolve_reference("0aaaa", &ids)?, ids[0]);
        assert!(resolve_reference("aaa", &ids).is_err(), "too short");
        assert!(resolve_reference("ffff", &ids).is_err(), "no match");
        let shared = vec![
            "0190a1b2-0000-7000-8000-000011112222".to_owned(),
            "0190a1b2-0000-7000-8000-000033332222".to_owned(),
        ];
        assert!(resolve_reference("2222", &shared).is_err(), "ambiguous");
        assert_eq!(resolve_reference("12222", &shared)?, shared[0]);
        Ok(())
    }

    #[test]
    fn requests_and_responses_round_trip_as_json() -> Result<()> {
        let requests = [
            Request::Status,
            Request::Add {
                text: "hi\n".into(),
            },
            Request::List {
                limit: 5,
                query: None,
                kinds: Some(vec![ItemKind::Text, ItemKind::Link]),
            },
            Request::Pin {
                id: "abcd".into(),
                pinned: true,
            },
            Request::Join {
                ticket: "scrip://pair/x".into(),
            },
            Request::SetSpool {
                url: Some("https://spool.example".into()),
            },
            Request::SetSpool { url: None },
            Request::AddFile {
                name: "photo.jpg".into(),
            },
            Request::ReadFile { id: "abcd".into() },
            Request::Clipboard,
            Request::SetClipboard { enabled: true },
            Request::SetClipboardNotify { enabled: false },
            Request::RemoveDevice {
                device: "phone".into(),
            },
            Request::Leave,
        ];
        for r in requests {
            let json = serde_json::to_string(&r).map_err(|e| CoreError::Invalid(e.to_string()))?;
            let back: Request =
                serde_json::from_str(&json).map_err(|e| CoreError::Invalid(e.to_string()))?;
            assert_eq!(back, r);
        }
        let json = r#"{"op":"list","limit":3}"#;
        let parsed: Request =
            serde_json::from_str(json).map_err(|e| CoreError::Invalid(e.to_string()))?;
        assert_eq!(
            parsed,
            Request::List {
                limit: 3,
                query: None,
                kinds: None,
            }
        );
        assert!(serde_json::from_str::<Request>(r#"{"op":"drop_tables"}"#).is_err());
        // Device removal and leaving carry no secrets and round-trip like the rest.
        let follow_up = [
            Response::Removed {
                node_id: "ab".repeat(32),
                name: "phone".into(),
                epoch: 2,
                reached: 1,
                unreached: vec!["cd".repeat(32)],
            },
            Response::Left {
                notified: vec!["ab".repeat(32)],
                unreached: Vec::new(),
            },
        ];
        for response in follow_up {
            let json =
                serde_json::to_string(&response).map_err(|e| CoreError::Invalid(e.to_string()))?;
            let back: Response =
                serde_json::from_str(&json).map_err(|e| CoreError::Invalid(e.to_string()))?;
            assert_eq!(back, response);
        }
        // A scratchpad save with or without the text it started from; older clients send none.
        let based = Request::SetPad {
            text: "new".into(),
            base: Some("old".into()),
        };
        let json = serde_json::to_string(&based).map_err(|e| CoreError::Invalid(e.to_string()))?;
        assert_eq!(
            serde_json::from_str::<Request>(&json)
                .map_err(|e| CoreError::Invalid(e.to_string()))?,
            based
        );
        let legacy: Request = serde_json::from_str(r#"{"op":"set_pad","text":"x"}"#)
            .map_err(|e| CoreError::Invalid(e.to_string()))?;
        assert_eq!(
            legacy,
            Request::SetPad {
                text: "x".into(),
                base: None
            }
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_data_directory_has_one_owner_at_a_time() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = lock_data_dir(dir.path())?;
        assert!(lock_data_dir(dir.path()).is_err());
        drop(first);
        assert!(lock_data_dir(dir.path()).is_ok());
        Ok(())
    }
}
