//! The service's guest-room requests (see [`crate::guest`]). Rooms are stored in this device's
//! database only; guest operations run one at a time.

use std::collections::HashSet;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use super::{Response, Service};
use crate::engine::now_ms;
use crate::error::{CoreError, Result};
use crate::files::{guess_mime, sanitize_file_name};
use crate::guest::{
    DEFAULT_GUEST_WEB, GuestRooms, RoomEntry, RoomRecord, check_ttl, parse_web_url, text_card,
};
use crate::model::{Item, NewItem};
use crate::net::with_engine;
use crate::spool::SpoolUrl;
use scrip_proto::GuestRoomKey;
use scrip_proto::guest::{CardBody, GuestCard, MAX_CARD_FILE};

/// What pulling guest rooms did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestPullReport {
    /// Rooms read.
    pub rooms: usize,
    /// Items imported into the feed (credited to `guest room <ref>`).
    pub imported: Vec<Item>,
    /// Envelopes refused (unreadable, malformed, or not importable).
    pub rejected: usize,
    /// Envelopes that failed to download this time (retried by the next pull).
    pub failed: usize,
    /// Whether more is waiting than one pull reads.
    pub more: bool,
    /// Rooms that could not be read, with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

fn now_secs() -> u64 {
    u64::try_from(now_ms() / 1000).unwrap_or(0)
}

fn created_ms() -> u64 {
    u64::try_from(now_ms()).unwrap_or(0)
}

impl Service {
    async fn load_rooms(&self) -> Result<GuestRooms> {
        let bytes = with_engine(&self.engine, |e| e.guest_rooms()).await?;
        let mut rooms = GuestRooms::load(bytes.as_deref())?;
        if rooms.prune(now_secs()) > 0 {
            self.save_rooms(&rooms).await?;
        }
        Ok(rooms)
    }

    async fn save_rooms(&self, rooms: &GuestRooms) -> Result<()> {
        let bytes = rooms.to_bytes()?;
        with_engine(&self.engine, move |e| e.set_guest_rooms(&bytes)).await
    }

    /// Forgets guest rooms that have expired (housekeeping).
    /// Skipped while a guest operation runs (it prunes on its own), so housekeeping never waits
    /// behind a slow upload.
    pub async fn prune_guest_rooms(&self) -> Result<()> {
        let Ok(_guard) = self.guest.try_lock() else {
            return Ok(());
        };
        self.load_rooms().await.map(drop)
    }

    /// Creates a room on `spool` (or the mesh's spool) living `ttl_secs`, and puts `texts` in it.
    pub(super) async fn guest_create(
        &self,
        ttl_secs: u64,
        spool: Option<String>,
        web: Option<String>,
        texts: Vec<String>,
    ) -> Result<Response> {
        check_ttl(ttl_secs)?;
        let web = parse_web_url(web.as_deref().unwrap_or(DEFAULT_GUEST_WEB))?;
        let spool = match spool {
            Some(url) => SpoolUrl::parse(&url)?,
            None => {
                let offline = self.offline;
                with_engine(&self.engine, move |e| Ok(e.spool_url(offline)))
                    .await?
                    .ok_or_else(|| {
                        CoreError::Invalid(
                            "no spool to hold the room: pass --spool URL or set the mesh's \
                             spool with `scrip spool set URL`"
                                .into(),
                        )
                    })?
            }
        };
        let cards = texts
            .iter()
            .map(|t| text_card(t, created_ms()))
            .collect::<Result<Vec<_>>>()?;
        let _guard = self.guest.lock().await;
        let key = GuestRoomKey::generate()?;
        let mut record = RoomRecord::new(&key, &spool, &web, now_secs(), ttl_secs);
        let room = record.open()?;
        // Stored before anything is uploaded, so a room can always be closed again.
        let mut rooms = self.load_rooms().await?;
        rooms.rooms.push(record.clone());
        self.save_rooms(&rooms).await?;
        for card in &cards {
            let reference = record.view()?.room;
            let id = room.post(card).await.map_err(|e| {
                CoreError::Invalid(format!(
                    "{e} (room {reference} is open; `scrip guest close {reference}` removes it)"
                ))
            })?;
            record.own.push(hex::encode(id));
            self.update_room(&record).await?;
        }
        Ok(Response::GuestRoom {
            room: record.view()?,
        })
    }

    async fn update_room(&self, record: &RoomRecord) -> Result<()> {
        let mut rooms = self.load_rooms().await?;
        let mailbox = record.mailbox_hex()?;
        let index = rooms.find(&mailbox)?;
        if let Some(slot) = rooms.rooms.get_mut(index) {
            *slot = record.clone();
        }
        self.save_rooms(&rooms).await
    }

    /// Puts a file (at most [`MAX_CARD_FILE`] bytes) into room `reference`.
    pub async fn guest_add_file(
        &self,
        reference: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<Response> {
        if bytes.len() > MAX_CARD_FILE {
            return Err(CoreError::Invalid(format!(
                "a guest room item holds at most {}",
                crate::files::format_size(u64::try_from(MAX_CARD_FILE).unwrap_or(u64::MAX))
            )));
        }
        let name = sanitize_file_name(name);
        let card = GuestCard {
            created_ms: created_ms(),
            body: CardBody::File {
                mime: guess_mime(&name).unwrap_or_default().to_owned(),
                name,
                bytes,
            },
        };
        let _guard = self.guest.lock().await;
        let rooms = self.load_rooms().await?;
        let mut record = rooms
            .rooms
            .get(rooms.find(reference)?)
            .cloned()
            .ok_or_else(|| CoreError::Invalid("no such room".into()))?;
        let id = record.open()?.post(&card).await?;
        record.own.push(hex::encode(id));
        self.update_room(&record).await?;
        Ok(Response::GuestRoom {
            room: record.view()?,
        })
    }

    pub(super) async fn guest_list(&self) -> Result<Response> {
        let _guard = self.guest.lock().await;
        let rooms = self
            .load_rooms()
            .await?
            .rooms
            .iter()
            .map(RoomRecord::view)
            .collect::<Result<Vec<_>>>()?;
        Ok(Response::GuestRooms { rooms })
    }

    /// Imports what others put in room `reference` (every open room when `None`).
    pub(super) async fn guest_pull(&self, reference: Option<String>) -> Result<Response> {
        let _guard = self.guest.lock().await;
        let rooms = self.load_rooms().await?;
        let records: Vec<RoomRecord> = match reference {
            Some(r) => vec![
                rooms
                    .rooms
                    .get(rooms.find(&r)?)
                    .cloned()
                    .ok_or_else(|| CoreError::Invalid("no such room".into()))?,
            ],
            None => rooms.rooms.clone(),
        };
        let mut report = GuestPullReport::default();
        for mut record in records {
            report.rooms += 1;
            let view = record.view()?;
            if let Err(e) = self.pull_room(&mut record, &mut report).await {
                report.errors.push(format!("room {}: {e}", view.room));
            }
        }
        if !report.imported.is_empty() {
            self.changed.notify_one();
        }
        Ok(Response::GuestPulled { report })
    }

    async fn pull_room(&self, record: &mut RoomRecord, report: &mut GuestPullReport) -> Result<()> {
        let room = record.open()?;
        let author = format!("guest room {}", record.view()?.room);
        let skip: HashSet<String> = record.own.iter().chain(&record.seen).cloned().collect();
        let (entries, failed, more) = room.read_new(&skip).await?;
        report.failed += failed;
        report.more |= more;
        for (id, entry) in entries {
            match entry {
                RoomEntry::Card(card) => match self.import_card(card, &author).await {
                    Ok(item) => report.imported.push(item),
                    // The feed refused the content itself: it never will accept it.
                    Err(e @ (CoreError::Invalid(_) | CoreError::InlineTooLarge { .. })) => {
                        tracing::debug!(error = %e, "a guest card could not be imported");
                        report.rejected += 1;
                    }
                    // A local failure (database, disk, file store): retried by the next pull.
                    Err(e) => {
                        tracing::warn!(error = %e, "importing a guest card failed");
                        report.failed += 1;
                        continue;
                    }
                },
                RoomEntry::Refused(why) => {
                    tracing::debug!(%why, "refused a guest room envelope");
                    report.rejected += 1;
                }
            }
            record.seen.push(id);
            self.update_room(record).await?;
        }
        Ok(())
    }

    /// Adds one untrusted guest card to the feed: text as text, a link as a link (as text if
    /// the feed refuses it), a file under its sanitized name with a MIME type guessed from that
    /// name (the claimed type is not trusted).
    async fn import_card(&self, card: GuestCard, author: &str) -> Result<Item> {
        let now = now_ms();
        let new = match card.body {
            CardBody::Text(text) => NewItem::Text { text },
            CardBody::Link(url) => {
                let author = author.to_owned();
                let link = NewItem::Link {
                    url: url.clone(),
                    title: None,
                };
                let added = with_engine(&self.engine, move |e| {
                    e.add_as(link, &author, now)
                        .or_else(|_| e.add_as(NewItem::Text { text: url }, &author, now))
                })
                .await?;
                return Ok(added);
            }
            CardBody::File { name, bytes, .. } => {
                let data = futures_util::stream::once(async move {
                    Ok::<_, std::io::Error>(Bytes::from(bytes))
                });
                return self.node.add_file_as(&name, author, data).await;
            }
        };
        let author = author.to_owned();
        with_engine(&self.engine, move |e| e.add_as(new, &author, now)).await
    }

    /// Deletes room `reference`'s envelopes from the spool and forgets its key.
    pub(super) async fn guest_close(&self, reference: &str) -> Result<Response> {
        let _guard = self.guest.lock().await;
        let mut rooms = self.load_rooms().await?;
        let index = rooms.find(reference)?;
        let record = rooms
            .rooms
            .get(index)
            .cloned()
            .ok_or_else(|| CoreError::Invalid("no such room".into()))?;
        let room = record.view()?.room;
        let deleted = record.open()?.delete_all().await?;
        rooms.rooms.remove(index);
        self.save_rooms(&rooms).await?;
        Ok(Response::GuestClosed { room, deleted })
    }
}
