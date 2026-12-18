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
    DEFAULT_GUEST_WEB, GuestRooms, MAX_PULL_BYTES, MAX_PULL_ENVELOPES, RoomEntry, RoomRecord,
    check_ttl, parse_web_url, text_card,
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
    /// Envelopes that failed this time (download or local storage; retried by the next pull).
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

/// The feed item an envelope becomes: derived from the room and the envelope, so importing the
/// same envelope again (say, after a crash between importing and recording it) is refused.
fn import_id(mailbox_hex: &str, envelope_id: &str) -> String {
    let digest = blake3::derive_key(
        "scrip-guest-import-id-v1 2026-12-13",
        format!("{mailbox_hex}/{envelope_id}").as_bytes(),
    );
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Shaped as a version-4 UUID so it passes the item id checks; its bits are not random.
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .hyphenated()
        .to_string()
}

fn no_room() -> CoreError {
    CoreError::Invalid("no such room".into())
}

impl Service {
    async fn load_rooms(&self) -> Result<GuestRooms> {
        let bytes = with_engine(&self.engine, |e| e.guest_rooms()).await?;
        let mut rooms = GuestRooms::load(bytes.as_deref())?;
        if rooms.prune(now_secs()) > 0 {
            self.save_rooms(&rooms, true).await?;
        }
        Ok(rooms)
    }

    /// Stores the room list; `scrub` when a key was dropped, so it does not linger in the WAL.
    async fn save_rooms(&self, rooms: &GuestRooms, scrub: bool) -> Result<()> {
        let bytes = rooms.to_bytes()?;
        with_engine(&self.engine, move |e| e.set_guest_rooms(&bytes, scrub)).await
    }

    async fn find_room(&self, reference: &str) -> Result<RoomRecord> {
        let rooms = self.load_rooms().await?;
        rooms
            .rooms
            .get(rooms.find(reference)?)
            .cloned()
            .ok_or_else(no_room)
    }

    async fn find_open_room(&self, reference: &str) -> Result<RoomRecord> {
        let record = self.find_room(reference).await?;
        if !record.is_open(now_secs()) {
            let view = record.view()?;
            return Err(CoreError::Invalid(format!(
                "room {} is {}",
                view.room,
                view.state.as_str()
            )));
        }
        Ok(record)
    }

    /// Housekeeping: forgets rooms past their sweep window, and deletes whatever a link holder
    /// put into closed or expired rooms since the last sweep. Skipped while a guest operation
    /// runs, so housekeeping never waits behind a slow upload.
    pub async fn sweep_guest_rooms(&self) -> Result<()> {
        let Ok(_guard) = self.guest.try_lock() else {
            return Ok(());
        };
        let now = now_secs();
        let due: Vec<RoomRecord> = self
            .load_rooms()
            .await?
            .rooms
            .into_iter()
            .filter(|r| r.sweep_due(now))
            .collect();
        for mut record in due {
            match record.open()?.delete_all(record.marker.as_deref()).await {
                Ok(deleted) if deleted > 0 => {
                    tracing::info!(deleted, "deleted envelopes left in a closed guest room");
                }
                Ok(_) => {}
                Err(e) => tracing::debug!(error = %e, "sweeping a guest room failed"),
            }
            record.swept_at = now;
            self.update_room(&record).await?;
        }
        Ok(())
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
        self.save_rooms(&rooms, false).await?;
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
        self.save_rooms(&rooms, false).await
    }

    /// Puts a file (at most [`MAX_CARD_FILE`] bytes, just under 25 MiB) into open room
    /// `reference`.
    pub async fn guest_add_file(
        &self,
        reference: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<Response> {
        if bytes.len() > MAX_CARD_FILE {
            return Err(CoreError::Invalid(format!(
                "a guest room item holds at most {MAX_CARD_FILE} bytes (just under 25 MiB)"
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
        let mut record = self.find_open_room(reference).await?;
        let id = record.open()?.post(&card).await?;
        record.own.push(hex::encode(id));
        self.update_room(&record).await?;
        Ok(Response::GuestRoom {
            room: record.view()?,
        })
    }

    /// Forgets which envelopes of room `reference` were handled, as if recording them had
    /// failed after importing. Test-only.
    #[doc(hidden)]
    pub async fn guest_forget_seen_for_test(&self, reference: &str) -> Result<()> {
        let _guard = self.guest.lock().await;
        let mut record = self.find_room(reference).await?;
        record.seen.clear();
        self.update_room(&record).await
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

    /// Imports what others put in open room `reference` (every open room when `None`).
    pub(super) async fn guest_pull(&self, reference: Option<String>) -> Result<Response> {
        let _guard = self.guest.lock().await;
        let records: Vec<RoomRecord> = match reference {
            Some(r) => vec![self.find_open_room(&r).await?],
            None => {
                let now = now_secs();
                self.load_rooms()
                    .await?
                    .rooms
                    .into_iter()
                    .filter(|r| r.is_open(now))
                    .collect()
            }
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

    /// Reads, imports and records one envelope at a time, so at most one card is in memory.
    async fn pull_room(&self, record: &mut RoomRecord, report: &mut GuestPullReport) -> Result<()> {
        let room = record.open()?;
        let mailbox = record.mailbox_hex()?;
        let author = format!("guest room {}", record.view()?.room);
        let skip: HashSet<String> = record.own.iter().chain(&record.seen).cloned().collect();
        let (mut count, mut bytes) = (0usize, 0u64);
        for listed in room.list().await? {
            let id = hex::encode(listed.id);
            if skip.contains(&id) {
                continue;
            }
            if count >= MAX_PULL_ENVELOPES || bytes.saturating_add(listed.size) > MAX_PULL_BYTES {
                report.more = true;
                break;
            }
            count += 1;
            bytes = bytes.saturating_add(listed.size);
            let entry = match room.read(&listed).await {
                Ok(Some(entry)) => entry,
                Ok(None) => continue,
                Err(e) => {
                    tracing::debug!(error = %e, "reading a guest room envelope failed");
                    report.failed += 1;
                    continue;
                }
            };
            match entry {
                RoomEntry::Card(GuestCard {
                    body: CardBody::Closed,
                    ..
                }) => {}
                RoomEntry::Card(card) => {
                    let item_id = import_id(&mailbox, &id);
                    match self.import_card(card, &author, &item_id).await {
                        Ok(Some(item)) => report.imported.push(item),
                        // Imported before (the record of it was lost): nothing to do.
                        Ok(None) => {}
                        // The feed refused the content itself: it never will accept it.
                        Err(e @ (CoreError::Invalid(_) | CoreError::InlineTooLarge { .. })) => {
                            tracing::debug!(error = %e, "a guest card could not be imported");
                            report.rejected += 1;
                        }
                        // A local failure (database, disk, file store): retried next pull.
                        Err(e) => {
                            tracing::warn!(error = %e, "importing a guest card failed");
                            report.failed += 1;
                            continue;
                        }
                    }
                }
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

    /// Adds one untrusted guest card to the feed as item `id`: text as text, a link as a link
    /// (as text if the feed refuses it), a file under its sanitized name with a MIME type
    /// guessed from that name (the claimed type is not trusted). `None` if `id` was imported
    /// before.
    async fn import_card(&self, card: GuestCard, author: &str, id: &str) -> Result<Option<Item>> {
        let now = now_ms();
        let known = {
            let id = id.to_owned();
            with_engine(&self.engine, move |e| Ok(e.knows_item(&id))).await?
        };
        if known {
            return Ok(None);
        }
        let new = match card.body {
            CardBody::Text(text) => NewItem::Text { text },
            CardBody::Link(url) => {
                let (author, id) = (author.to_owned(), id.to_owned());
                let link = NewItem::Link {
                    url: url.clone(),
                    title: None,
                };
                let added = with_engine(&self.engine, move |e| {
                    e.add_with_id(link, &author, &id, now)
                        .or_else(|_| e.add_with_id(NewItem::Text { text: url }, &author, &id, now))
                })
                .await?;
                return Ok(Some(added));
            }
            CardBody::File { name, bytes, .. } => {
                let data = futures_util::stream::once(async move {
                    Ok::<_, std::io::Error>(Bytes::from(bytes))
                });
                return self
                    .node()?
                    .add_file_as(&name, author, Some(id), data)
                    .await
                    .map(Some);
            }
            CardBody::Closed => return Ok(None),
        };
        let (author, id) = (author.to_owned(), id.to_owned());
        with_engine(&self.engine, move |e| e.add_with_id(new, &author, &id, now))
            .await
            .map(Some)
    }

    /// Closes room `reference`: deletes everything in its mailbox, leaves a closing marker that
    /// guest pages honour, and keeps deleting what link holders add until the key is forgotten
    /// (see [`crate::guest`]). Closing a closed or expired room sweeps it again now.
    pub(super) async fn guest_close(&self, reference: &str) -> Result<Response> {
        let _guard = self.guest.lock().await;
        let mut record = self.find_room(reference).await?;
        let now = now_secs();
        let room = record.open()?;
        let deleted = room.delete_all(record.marker.as_deref()).await?;
        if record.is_open(now) {
            let marker = GuestCard {
                created_ms: created_ms(),
                body: CardBody::Closed,
            };
            match room.post(&marker).await {
                Ok(id) => record.marker = Some(hex::encode(id)),
                Err(e) => tracing::warn!(error = %e, "leaving a closing marker failed"),
            }
            record.closed_at = Some(now);
        }
        record.swept_at = now;
        self.update_room(&record).await?;
        Ok(Response::GuestClosed {
            room: record.view()?.room,
            deleted,
            forget_at: record.forget_at(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_ids_are_stable_valid_and_distinct() {
        let a = import_id(&"ab".repeat(32), &"01".repeat(32));
        assert_eq!(a, import_id(&"ab".repeat(32), &"01".repeat(32)));
        assert!(crate::doc::is_item_id(&a), "{a}");
        assert_ne!(a, import_id(&"ab".repeat(32), &"02".repeat(32)));
        assert_ne!(a, import_id(&"cd".repeat(32), &"01".repeat(32)));
    }
}
