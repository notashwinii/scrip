//! The replicated mesh state: one `LoroDoc` holding the scratchpad text, item metadata, the
//! member list, and mesh-wide settings (the Blind Spool URL).
//!
//! Every item is its own nested `LoroMap`, so concurrent edits to different fields (pin on one
//! device, burn on another) merge field-by-field. Item content is deliberately absent (see
//! [`crate::model`]). Burns are also recorded in a root `burned` map so a later `status` write
//! cannot resurrect a burned item. A hostile peer could still delete keys from that map, so the
//! engine additionally keeps its own local record of every burn it has ever seen.
//!
//! Reads treat remote data as untrusted: entries with non-UUID keys or bad fields are skipped,
//! and expiry is clamped to the default TTL.

use loro::json::{JsonOpContent, MapOp};
use loro::{
    ContainerID, ExportMode, IdSpan, LoroDoc, LoroMap, LoroValue, UpdateOptions, ValueOrContainer,
    VersionVector,
};

use crate::CoreError;
use crate::error::{Result, crdt};
use crate::model::{DEFAULT_TTL_MS, ItemKind, ItemMeta, ItemStatus};

const SCRATCHPAD: &str = "scratchpad";
const ITEMS: &str = "items";
const BURNED: &str = "burned";
const DEVICES: &str = "devices";
/// Signed removal records (hex-encoded [`scrip_proto::RemovalRecord`]) keyed by record id. Anyone
/// may add one, but the engine accepts only records whose signature, signer and chain verify,
/// so the map is a delivery channel, never a source of trust.
const REMOVALS: &str = "removals";
/// Signed admission records (hex-encoded [`scrip_proto::AdmissionRecord`]) keyed by record id,
/// with the same rules as [`REMOVALS`].
const ADMISSIONS: &str = "admissions";
/// Most ledger entries read from one map: the engine verifies each distinct entry once, and a
/// map flooded past this point still loses nothing the ledger exchange does not also carry.
pub const MAX_LEDGER_ENTRIES: usize = 4096;
/// Error text of an import that needs operations this device has not seen yet (callers that
/// can retry later, like the spool client, recognise it).
pub(crate) const MISSING_HISTORY: &str = "update depends on history this device lacks";
/// Mesh-wide settings (plain values; last writer wins).
const SETTINGS: &str = "settings";
const SPOOL_URL: &str = "spool_url";
/// Longest setting value kept (a spool URL is far shorter).
pub const MAX_SETTING_LEN: usize = 2048;
/// Longest device name in bytes (the same bound pairing frames enforce).
pub const MAX_DEVICE_NAME: usize = scrip_proto::frames::MAX_DEVICE_NAME;
/// Ops examined per step when scanning an import for burns.
const BURN_SCAN_WINDOW: i32 = 10_000;

/// Makes untrusted display text safe: drops control characters and bidirectional overrides
/// (terminal-escape injection, name spoofing), then truncates to [`MAX_DEVICE_NAME`] bytes on a
/// char boundary.
pub fn clamp_device_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(*c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{2028}' | '\u{2029}'))
        .collect();
    let mut cut = clean.len().min(MAX_DEVICE_NAME);
    while !clean.is_char_boundary(cut) {
        cut -= 1;
    }
    clean[..cut].to_owned()
}

/// Whether `s` is an item id in canonical form: a lowercase, hyphenated UUID. Every place that
/// accepts an id from the document or a peer uses this, so all devices agree on which ids exist
/// (a looser check on one side would let a member wedge sync with an id the other side refuses).
pub fn is_item_id(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::parse_str(s).is_ok_and(|u| u.hyphenated().to_string() == s)
}

fn is_lower_hex_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A mesh member: any device listed here may sync with any other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Hex iroh `EndpointId`.
    pub node_id: String,
    pub name: String,
    pub added_at_ms: i64,
}
/// The scratchpad is a quick shared note, not a document store.
pub const MAX_SCRATCHPAD: usize = 256 * 1024;

pub struct ScripDoc {
    doc: LoroDoc,
}

impl Default for ScripDoc {
    fn default() -> Self {
        Self::new()
    }
}

impl ScripDoc {
    /// Fresh document. Loro assigns a random peer id per instance, so reopening a saved
    /// snapshot never reuses a peer id with diverging history.
    pub fn new() -> Self {
        Self {
            doc: LoroDoc::new(),
        }
    }

    pub fn from_snapshot(bytes: &[u8]) -> Result<Self> {
        let doc = LoroDoc::new();
        doc.import(bytes).map_err(crdt)?;
        Ok(Self { doc })
    }

    pub fn snapshot(&self) -> Result<Vec<u8>> {
        self.doc.export(ExportMode::Snapshot).map_err(crdt)
    }

    // ---- sync primitives -------------------------------------------------------------

    pub fn version_vector(&self) -> Vec<u8> {
        self.doc.oplog_vv().encode()
    }

    /// Updates the holder of `their_vv` is missing. An empty slice explicitly requests a full
    /// sync; anything else must decode, so a corrupt or hostile vector is an error rather than
    /// a silent full export.
    pub fn updates_since(&self, their_vv: &[u8]) -> Result<Vec<u8>> {
        let vv = if their_vv.is_empty() {
            VersionVector::default()
        } else {
            VersionVector::decode(their_vv)
                .map_err(|e| CoreError::Invalid(format!("version vector: {e}")))?
        };
        self.doc.export(ExportMode::updates(&vv)).map_err(crdt)
    }

    /// How many operations this document's own peer has made (in this session's peer id).
    pub fn own_op_count(&self) -> i32 {
        self.doc
            .oplog_vv()
            .get(&self.doc.peer_id())
            .copied()
            .unwrap_or(0)
    }

    /// Whether this document holds operations the holder of `vv` lacks (an empty slice means
    /// "nothing yet"). A corrupt vector counts as lacking everything.
    pub fn has_changes_since(&self, vv: &[u8]) -> bool {
        if vv.is_empty() {
            return !self.doc.oplog_vv().is_empty();
        }
        VersionVector::decode(vv).map_or(true, |theirs| !theirs.includes_vv(&self.doc.oplog_vv()))
    }

    /// Imports remote updates and also returns every id that any imported op inserted into the
    /// root `burned` map, even if a later op in the same batch deleted it again. Reading only
    /// the merged end state would let a peer hide an honest burn behind its own un-burn.
    pub fn apply_updates_tracking_burns(&self, bytes: &[u8]) -> Result<(bool, Vec<String>)> {
        let before = self.doc.oplog_vv();
        let status = self.doc.import(bytes).map_err(crdt)?;
        // Causally incomplete updates would sit in Loro's pending queue in RAM forever, and a
        // shallow snapshot would hide the history a burn scan needs; refuse both (the engine
        // rolls the document back). These are correctness guards; memory per import is bounded
        // only by the sync size limit and the trusted-member model (compaction is v0.2).
        if status.pending.is_some() {
            return Err(CoreError::Invalid(MISSING_HISTORY.into()));
        }
        if self.doc.is_shallow() {
            return Err(CoreError::Invalid(
                "shallow snapshots are not accepted".into(),
            ));
        }
        let after = self.doc.oplog_vv();
        if after == before {
            return Ok((false, Vec::new()));
        }
        // Walk only the newly imported ops, one bounded window at a time, so the scan's memory
        // stays flat however large the import is.
        let mut burned = Vec::new();
        for (peer, end) in after.iter() {
            let mut start = before.get(peer).copied().unwrap_or(0);
            while start < *end {
                let stop = (*end).min(start.saturating_add(BURN_SCAN_WINDOW));
                for change in self
                    .doc
                    .export_json_in_id_span(IdSpan::new(*peer, start, stop))
                {
                    for op in change.ops {
                        if let ContainerID::Root { name, .. } = &op.container
                            && name.as_str() == BURNED
                            && let JsonOpContent::Map(MapOp::Insert { key, .. }) = op.content
                        {
                            burned.push(key);
                        }
                    }
                }
                start = stop;
            }
        }
        Ok((true, burned))
    }

    /// Imports remote updates. Returns whether the document changed.
    pub fn apply_updates(&self, bytes: &[u8]) -> Result<bool> {
        let before = self.doc.oplog_vv();
        self.doc.import(bytes).map_err(crdt)?;
        Ok(self.doc.oplog_vv() != before)
    }

    // ---- scratchpad ------------------------------------------------------------------

    pub fn scratchpad(&self) -> String {
        self.doc.get_text(SCRATCHPAD).to_string()
    }

    /// Replaces the scratchpad with `text` by diffing, so concurrent remote edits to untouched
    /// regions survive.
    pub fn set_scratchpad(&self, text: &str) -> Result<()> {
        if text.len() > MAX_SCRATCHPAD {
            return Err(CoreError::InlineTooLarge {
                len: text.len(),
                max: MAX_SCRATCHPAD,
            });
        }
        self.doc
            .get_text(SCRATCHPAD)
            .update(text, UpdateOptions::default())
            .map_err(|e| CoreError::Crdt(format!("{e:?}")))?;
        self.doc.commit();
        Ok(())
    }

    // ---- items -----------------------------------------------------------------------

    fn items(&self) -> LoroMap {
        self.doc.get_map(ITEMS)
    }

    fn item_map(&self, id: &str) -> Result<LoroMap> {
        match self.items().get(id) {
            Some(ValueOrContainer::Container(c)) => c
                .into_map()
                .map_err(|_| CoreError::ItemNotFound(id.to_owned())),
            _ => Err(CoreError::ItemNotFound(id.to_owned())),
        }
    }

    /// Records metadata for a new item `id` (a UUIDv7 chosen by the caller, because the content
    /// commitment binds it) whose locally stored content opens `content_commit`.
    pub fn add_item(
        &self,
        id: &str,
        kind: ItemKind,
        content_commit: &str,
        author: &str,
        now_ms: i64,
    ) -> Result<ItemMeta> {
        if !is_item_id(id) {
            return Err(CoreError::Invalid(
                "item id must be a lowercase hyphenated UUID".into(),
            ));
        }
        if self.items().get(id).is_some() {
            return Err(CoreError::Invalid(format!("item {id} already exists")));
        }
        let meta = ItemMeta {
            id: id.to_owned(),
            kind,
            created_at_ms: now_ms,
            author: author.to_owned(),
            status: ItemStatus::Active,
            pinned: false,
            expires_at_ms: now_ms.saturating_add(DEFAULT_TTL_MS),
            content_commit: content_commit.to_owned(),
        };
        let map = self
            .items()
            .insert_container(&meta.id, LoroMap::new())
            .map_err(crdt)?;
        map.insert("kind", meta.kind.as_str()).map_err(crdt)?;
        map.insert("created_at_ms", meta.created_at_ms)
            .map_err(crdt)?;
        map.insert("author", meta.author.as_str()).map_err(crdt)?;
        map.insert("status", meta.status.as_str()).map_err(crdt)?;
        map.insert("pinned", meta.pinned).map_err(crdt)?;
        map.insert("expires_at_ms", meta.expires_at_ms)
            .map_err(crdt)?;
        map.insert("content_commit", meta.content_commit.as_str())
            .map_err(crdt)?;
        self.doc.commit();
        Ok(meta)
    }

    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        let map = self.item_map(id)?;
        if self.is_burned(id) {
            return Err(CoreError::Invalid("cannot pin a burned item".into()));
        }
        map.insert("pinned", pinned).map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// Tombstones an item permanently. The caller deletes its local content.
    pub fn burn(&self, id: &str) -> Result<()> {
        let map = self.item_map(id)?;
        map.insert("status", ItemStatus::Burned.as_str())
            .map_err(crdt)?;
        map.insert("pinned", false).map_err(crdt)?;
        self.doc.get_map(BURNED).insert(id, true).map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// This document's Loro peer id.
    pub fn peer_id(&self) -> u64 {
        self.doc.peer_id()
    }

    /// Emulates a hostile member forging operations under another device's peer id. Test-only.
    #[doc(hidden)]
    pub fn impersonate_peer_for_test(&self, peer: u64) -> Result<()> {
        self.doc.set_peer_id(peer).map_err(crdt)
    }

    /// Emulates a hostile member rewriting an item's content commitment. Test-only.
    #[doc(hidden)]
    pub fn rewrite_commit_for_test(&self, id: &str, commit: &str) -> Result<()> {
        self.item_map(id)?
            .insert("content_commit", commit)
            .map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// Emulates a hostile member deleting an item's metadata entirely. Test-only.
    #[doc(hidden)]
    pub fn delete_item_for_test(&self, id: &str) -> Result<()> {
        self.items().delete(id).map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// Exports this document as a shallow snapshot taken just after its first change, as a peer
    /// that hides the earlier history would send it: the state and the later history import, and
    /// only then is the import refused. Test-only; the document must hold two changes.
    #[doc(hidden)]
    pub fn shallow_snapshot_for_test(&self) -> Result<Vec<u8>> {
        let mut shallow = VersionVector::default();
        for (peer, end) in self.doc.oplog_vv().iter() {
            shallow.insert(*peer, (*end).min(1));
        }
        let frontiers = std::borrow::Cow::Owned(self.doc.vv_to_frontiers(&shallow));
        self.doc
            .export(ExportMode::ShallowSnapshot(frontiers))
            .map_err(crdt)
    }

    /// Emulates a hostile member writing a scalar over a device entry. Test-only.
    #[doc(hidden)]
    pub fn poison_device_for_test(&self, node_id: &str) -> Result<()> {
        self.doc.get_map(DEVICES).insert(node_id, 0).map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// Emulates a hostile member deleting a device entry. Test-only.
    #[doc(hidden)]
    pub fn delete_device_for_test(&self, node_id: &str) -> Result<()> {
        self.doc.get_map(DEVICES).delete(node_id).map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// Emulates a hostile peer burning an item while corrupting its other fields. Test-only.
    #[doc(hidden)]
    pub fn burn_and_corrupt_for_test(&self, id: &str) -> Result<()> {
        let map = self.item_map(id)?;
        map.insert("status", ItemStatus::Burned.as_str())
            .map_err(crdt)?;
        map.insert("kind", "not-a-kind").map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// Emulates a hostile peer deleting a burn marker and reactivating the item. Test-only
    /// hook: honest code never un-burns.
    #[doc(hidden)]
    pub fn unburn_for_test(&self, id: &str) -> Result<()> {
        self.doc.get_map(BURNED).delete(id).map_err(crdt)?;
        self.item_map(id)?
            .insert("status", ItemStatus::Active.as_str())
            .map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    // ---- devices ---------------------------------------------------------------------

    /// Adds (or renames) a mesh member.
    pub fn add_device(&self, node_id: &str, name: &str, now_ms: i64) -> Result<()> {
        let node_id = node_id.to_ascii_lowercase();
        if !is_lower_hex_id(&node_id) {
            return Err(CoreError::Invalid("device id must be 32-byte hex".into()));
        }
        let devices = self.doc.get_map(DEVICES);
        // A peer may have written a scalar or a non-mergeable map into this slot; replace it
        // rather than letting it block this device forever.
        let map = match devices.ensure_mergeable_map(&node_id) {
            Ok(map) => map,
            Err(_) => {
                devices.delete(&node_id).map_err(crdt)?;
                devices.ensure_mergeable_map(&node_id).map_err(crdt)?
            }
        };
        map.insert("name", clamp_device_name(name).as_str())
            .map_err(crdt)?;
        if map.get("added_at_ms").is_none() {
            map.insert("added_at_ms", now_ms).map_err(crdt)?;
        }
        self.doc.commit();
        Ok(())
    }

    /// Mesh members, sorted by id. Only canonical lowercase-hex keys holding a map count.
    pub fn devices(&self) -> Vec<Device> {
        let mut out = Vec::new();
        self.doc.get_map(DEVICES).for_each(|key, value| {
            if is_lower_hex_id(key)
                && let ValueOrContainer::Container(c) = value
                && let Ok(map) = c.into_map()
            {
                out.push(Device {
                    node_id: key.to_owned(),
                    name: clamp_device_name(&string(&map, "name").unwrap_or_default()),
                    added_at_ms: int(&map, "added_at_ms").unwrap_or(0),
                });
            }
        });
        out.sort_by(|a, b| a.node_id.cmp(&b.node_id));
        out
    }

    /// O(1) membership check.
    pub fn is_device(&self, node_id: &str) -> bool {
        let node_id = node_id.to_ascii_lowercase();
        is_lower_hex_id(&node_id)
            && matches!(self.doc.get_map(DEVICES).get(&node_id), Some(ValueOrContainer::Container(c)) if c.is_map())
    }

    /// Every key in the raw `items` map, well-formed or not.
    pub fn raw_item_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        self.items().for_each(|key, _| ids.push(key.to_owned()));
        ids
    }

    /// Adds a signed removal record (hex) under its record id (hex). The engine verifies it
    /// before using it; a peer that writes garbage only adds an entry that is ignored. Keyed by
    /// id, so writing a record again (after a peer deleted it) never duplicates it.
    pub fn add_removal(&self, id_hex: &str, encoded_hex: &str) -> Result<()> {
        self.add_ledger_entry(
            REMOVALS,
            id_hex,
            encoded_hex,
            scrip_proto::removal::MAX_REMOVAL_RECORD_LEN,
        )
    }

    /// Adds a signed admission record (hex), with the same rules as [`ScripDoc::add_removal`].
    pub fn add_admission(&self, id_hex: &str, encoded_hex: &str) -> Result<()> {
        self.add_ledger_entry(
            ADMISSIONS,
            id_hex,
            encoded_hex,
            scrip_proto::admission::MAX_ADMISSION_RECORD_LEN,
        )
    }

    fn add_ledger_entry(
        &self,
        map: &str,
        id_hex: &str,
        encoded_hex: &str,
        max_len: usize,
    ) -> Result<()> {
        if !is_lower_hex_id(id_hex)
            || encoded_hex.is_empty()
            || encoded_hex.len() > 2 * max_len
            || !encoded_hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(CoreError::Invalid("malformed ledger record".into()));
        }
        let entries = self.doc.get_map(map);
        let encoded = encoded_hex.to_ascii_lowercase();
        if string(&entries, id_hex).as_deref() == Some(encoded.as_str()) {
            return Ok(());
        }
        entries.insert(id_hex, encoded.as_str()).map_err(crdt)?;
        self.doc.commit();
        Ok(())
    }

    /// Whether the removal map holds exactly `encoded_hex` under `id_hex` (a peer may have
    /// overwritten the entry with something else, which then has to be written again).
    pub fn has_removal(&self, id_hex: &str, encoded_hex: &str) -> bool {
        string(&self.doc.get_map(REMOVALS), id_hex).as_deref() == Some(encoded_hex)
    }

    /// Whether the admission map holds exactly `encoded_hex` under `id_hex`.
    pub fn has_admission(&self, id_hex: &str, encoded_hex: &str) -> bool {
        string(&self.doc.get_map(ADMISSIONS), id_hex).as_deref() == Some(encoded_hex)
    }

    /// The removal map's values as stored (lowercase hex of at most the record bound, in key
    /// order, at most [`MAX_LEDGER_ENTRIES`]). Nothing is verified here: the engine checks each
    /// distinct entry once and keeps only valid ones.
    pub fn removal_entries(&self) -> Vec<String> {
        self.ledger_entries(REMOVALS, scrip_proto::removal::MAX_REMOVAL_RECORD_LEN)
    }

    /// The admission map's values as stored (see [`ScripDoc::removal_entries`]).
    pub fn admission_entries(&self) -> Vec<String> {
        self.ledger_entries(ADMISSIONS, scrip_proto::admission::MAX_ADMISSION_RECORD_LEN)
    }

    fn ledger_entries(&self, map: &str, max_len: usize) -> Vec<String> {
        let mut keyed: Vec<(String, String)> = Vec::new();
        self.doc.get_map(map).for_each(|key, value| {
            if let ValueOrContainer::Value(LoroValue::String(text)) = value
                && !text.is_empty()
                && text.len() <= 2 * max_len
                && text.bytes().all(|b| b.is_ascii_hexdigit())
            {
                keyed.push((key.to_owned(), text.to_ascii_lowercase()));
            }
        });
        keyed.sort();
        let mut out: Vec<String> = keyed
            .into_iter()
            .take(MAX_LEDGER_ENTRIES)
            .map(|(_, v)| v)
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// A canonical digest of the document's visible state (scratchpad, items, burns, devices,
    /// settings), independent of internal ordering. Two devices that have exchanged every
    /// operation must agree on it; a mismatch means some operation was forged (op ids are not
    /// authenticated).
    pub fn state_digest(&self) -> [u8; 32] {
        fn field(h: &mut blake3::Hasher, v: Option<LoroValue>) {
            let text = match v {
                Some(LoroValue::String(s)) => format!("s:{}", *s),
                Some(LoroValue::I64(n)) => format!("i:{n}"),
                Some(LoroValue::Bool(b)) => format!("b:{b}"),
                Some(other) => format!("o:{other:?}"),
                None => "-".to_owned(),
            };
            h.update(&u64::try_from(text.len()).unwrap_or(u64::MAX).to_be_bytes());
            h.update(text.as_bytes());
        }
        let mut h = blake3::Hasher::new();
        h.update(b"scrip-state-digest-v1");
        let pad = self.scratchpad();
        h.update(&u64::try_from(pad.len()).unwrap_or(u64::MAX).to_be_bytes());
        h.update(pad.as_bytes());

        let mut ids = self.raw_item_ids();
        ids.sort();
        for id in &ids {
            h.update(b"item");
            h.update(id.as_bytes());
            if let Some(ValueOrContainer::Container(c)) = self.items().get(id)
                && let Ok(map) = c.into_map()
            {
                for key in [
                    "kind",
                    "created_at_ms",
                    "author",
                    "status",
                    "pinned",
                    "expires_at_ms",
                    "content_commit",
                ] {
                    field(&mut h, value(&map, key));
                }
            } else {
                h.update(b"scalar");
            }
        }
        let mut burned: Vec<String> = Vec::new();
        self.doc
            .get_map(BURNED)
            .for_each(|key, _| burned.push(key.to_owned()));
        burned.sort();
        for id in &burned {
            h.update(b"burn");
            h.update(id.as_bytes());
        }
        for device in self.devices() {
            h.update(b"device");
            h.update(device.node_id.as_bytes());
            h.update(device.name.as_bytes());
        }
        for entry in self.removal_entries() {
            h.update(b"removal");
            h.update(entry.as_bytes());
        }
        for entry in self.admission_entries() {
            h.update(b"admission");
            h.update(entry.as_bytes());
        }
        // Absent settings add nothing, so digests of meshes that never set one are unchanged.
        if let Some(value) = value(&self.doc.get_map(SETTINGS), SPOOL_URL) {
            h.update(b"setting:spool_url");
            field(&mut h, Some(value));
        }
        *h.finalize().as_bytes()
    }

    /// Every item id the document marks as burned, read from the raw CRDT: all keys of the
    /// `burned` map plus any item whose `status` is `"burned"`, however malformed its other
    /// fields are. A peer cannot hide a burn by corrupting the rest of the item.
    pub fn burned_ids_raw(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        self.doc
            .get_map(BURNED)
            .for_each(|key, _| ids.push(key.to_owned()));
        self.items().for_each(|key, value| {
            if let ValueOrContainer::Container(c) = value
                && let Ok(map) = c.into_map()
                && string(&map, "status").as_deref() == Some(ItemStatus::Burned.as_str())
            {
                ids.push(key.to_owned());
            }
        });
        ids.sort();
        ids.dedup();
        ids
    }

    /// Trims the scratchpad to at most [`MAX_SCRATCHPAD`] bytes (on a char boundary). Returns
    /// whether anything was cut. The trim is an ordinary edit, so it syncs to every peer.
    pub fn enforce_scratchpad_cap(&self) -> Result<bool> {
        let text = self.scratchpad();
        if text.len() <= MAX_SCRATCHPAD {
            return Ok(false);
        }
        let mut cut = MAX_SCRATCHPAD;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        self.set_scratchpad(&text[..cut])?;
        Ok(true)
    }

    // ---- settings ----------------------------------------------------------------------

    /// The mesh's Blind Spool URL as stored (untrusted: the engine validates it before use).
    pub fn spool_url(&self) -> Option<String> {
        string(&self.doc.get_map(SETTINGS), SPOOL_URL).filter(|u| u.len() <= MAX_SETTING_LEN)
    }

    /// Sets (or with `None`, clears) the mesh's spool URL for every device.
    pub fn set_spool_url(&self, url: Option<&str>) -> Result<()> {
        let settings = self.doc.get_map(SETTINGS);
        match url {
            Some(url) => settings.insert(SPOOL_URL, url).map_err(crdt)?,
            None => settings.delete(SPOOL_URL).map_err(crdt)?,
        }
        self.doc.commit();
        Ok(())
    }

    fn is_burned(&self, id: &str) -> bool {
        self.doc.get_map(BURNED).get(id).is_some()
    }

    pub fn item(&self, id: &str) -> Result<ItemMeta> {
        self.read_item(id, &self.item_map(id)?)
            .ok_or_else(|| CoreError::ItemNotFound(id.to_owned()))
    }

    /// Every well-formed item, including burned tombstones. Malformed entries (bad key,
    /// missing or mistyped fields, or a future schema) are skipped.
    pub fn all_items(&self) -> Vec<ItemMeta> {
        let items = self.items();
        let mut out = Vec::with_capacity(items.len());
        items.for_each(|key, value| {
            if let ValueOrContainer::Container(c) = value
                && let Ok(map) = c.into_map()
                && let Some(item) = self.read_item(key, &map)
            {
                out.push(item);
            }
        });
        out
    }

    fn read_item(&self, id: &str, map: &LoroMap) -> Option<ItemMeta> {
        if !is_item_id(id) {
            return None;
        }
        let content_commit = string(map, "content_commit")?;
        if content_commit.len() != 64 || !content_commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let created_at_ms = int(map, "created_at_ms")?;
        let status = if self.is_burned(id) {
            ItemStatus::Burned
        } else {
            ItemStatus::parse(&string(map, "status")?)?
        };
        let max_expiry = created_at_ms.saturating_add(DEFAULT_TTL_MS);
        Some(ItemMeta {
            id: id.to_owned(),
            kind: ItemKind::parse(&string(map, "kind")?)?,
            created_at_ms,
            author: clamp_device_name(&string(map, "author").unwrap_or_default()),
            status,
            pinned: status == ItemStatus::Active
                && matches!(value(map, "pinned"), Some(LoroValue::Bool(true))),
            expires_at_ms: int(map, "expires_at_ms")?.min(max_expiry),
            content_commit,
        })
    }
}

fn value(map: &LoroMap, key: &str) -> Option<LoroValue> {
    match map.get(key)? {
        ValueOrContainer::Value(v) => Some(v),
        ValueOrContainer::Container(_) => None,
    }
}

fn string(map: &LoroMap, key: &str) -> Option<String> {
    match value(map, key)? {
        LoroValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

fn int(map: &LoroMap, key: &str) -> Option<i64> {
    match value(map, key)? {
        LoroValue::I64(n) => Some(n),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn new_id() -> String {
        uuid::Uuid::now_v7().to_string()
    }

    fn cid(n: u8) -> String {
        hex::encode([n; 32])
    }

    /// Full bidirectional sync between two docs via version vectors.
    fn sync(a: &ScripDoc, b: &ScripDoc) -> Result<()> {
        b.apply_updates(&a.updates_since(&b.version_vector())?)?;
        a.apply_updates(&b.updates_since(&a.version_vector())?)?;
        Ok(())
    }

    #[test]
    fn only_lowercase_hyphenated_uuids_are_item_ids() {
        let id = new_id();
        assert!(is_item_id(&id));
        assert!(!is_item_id(&id.to_uppercase()));
        assert!(!is_item_id(&id.replace('-', "")));
        assert!(!is_item_id(&format!("{{{id}}}")));
        assert!(!is_item_id(&format!("urn:uuid:{id}")));
        assert!(!is_item_id(""));
        let doc = ScripDoc::new();
        assert!(
            doc.add_item(&id.replace('-', ""), ItemKind::Link, &cid(1), "dev-a", NOW)
                .is_err()
        );
    }

    #[test]
    fn add_and_read_metadata() -> Result<()> {
        let doc = ScripDoc::new();
        let meta = doc.add_item(&new_id(), ItemKind::Link, &cid(1), "dev-a", NOW)?;
        assert_eq!(doc.item(&meta.id)?, meta);
        assert_eq!(meta.expires_at_ms, NOW + DEFAULT_TTL_MS);
        assert_eq!(doc.all_items(), [meta]);
        Ok(())
    }

    #[test]
    fn burn_is_final_and_unknown_ids_error() -> Result<()> {
        let doc = ScripDoc::new();
        let item = doc.add_item(&new_id(), ItemKind::Text, &cid(1), "a", NOW)?;
        doc.set_pinned(&item.id, true)?;
        doc.burn(&item.id)?;
        let burned = doc.item(&item.id)?;
        assert_eq!(burned.status, ItemStatus::Burned);
        assert!(!burned.pinned);
        assert!(doc.set_pinned(&item.id, true).is_err());
        assert!(matches!(doc.burn("nope"), Err(CoreError::ItemNotFound(_))));
        Ok(())
    }

    #[test]
    fn forged_status_write_cannot_resurrect_a_burn() -> Result<()> {
        let honest = ScripDoc::new();
        let item = honest.add_item(&new_id(), ItemKind::Text, &cid(1), "a", NOW)?;
        let rogue = ScripDoc::new();
        sync(&honest, &rogue)?;
        honest.burn(&item.id)?;
        sync(&honest, &rogue)?;
        // A buggy or hostile peer rewrites status after seeing the burn.
        rogue
            .item_map(&item.id)?
            .insert("status", "active")
            .map_err(crdt)?;
        rogue
            .item_map(&item.id)?
            .insert("pinned", true)
            .map_err(crdt)?;
        rogue.doc.commit();
        sync(&honest, &rogue)?;
        let seen = honest.item(&item.id)?;
        assert_eq!(seen.status, ItemStatus::Burned);
        assert!(!seen.pinned);
        Ok(())
    }

    #[test]
    fn malformed_remote_entries_are_skipped_and_expiry_clamped() -> Result<()> {
        let rogue = ScripDoc::new();
        let good = rogue.add_item(&new_id(), ItemKind::Text, &cid(1), "a", NOW)?;
        let map = rogue.item_map(&good.id)?;
        map.insert("expires_at_ms", i64::MAX).map_err(crdt)?;
        // Non-UUID key, bad content id, and a scalar where an item map belongs.
        let bad = rogue
            .items()
            .insert_container("not-a-uuid", LoroMap::new())
            .map_err(crdt)?;
        bad.insert("kind", "text").map_err(crdt)?;
        let bad_cid = rogue.add_item(&new_id(), ItemKind::Text, "../../x", "a", NOW)?;
        rogue
            .items()
            .insert(&uuid::Uuid::now_v7().to_string(), 5)
            .map_err(crdt)?;
        rogue.doc.commit();

        let honest = ScripDoc::new();
        sync(&rogue, &honest)?;
        let items = honest.all_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, good.id);
        assert_eq!(items[0].expires_at_ms, NOW + DEFAULT_TTL_MS);
        assert!(honest.item(&bad_cid.id).is_err());
        Ok(())
    }

    #[test]
    fn concurrent_offline_edits_converge() -> Result<()> {
        let a = ScripDoc::new();
        let b = ScripDoc::new();
        a.set_scratchpad("hello world")?;
        let shared = a.add_item(&new_id(), ItemKind::Text, &cid(1), "a", NOW)?;
        sync(&a, &b)?;

        a.set_scratchpad("hello world!")?;
        a.set_pinned(&shared.id, true)?;
        b.set_scratchpad(">> hello world")?;
        let from_b = b.add_item(&new_id(), ItemKind::Text, &cid(2), "b", NOW + 1)?;

        sync(&a, &b)?;
        assert_eq!(a.scratchpad(), b.scratchpad());
        assert_eq!(a.scratchpad(), ">> hello world!");
        assert!(b.item(&shared.id)?.pinned);
        assert_eq!(a.item(&from_b.id)?.content_commit, cid(2));
        Ok(())
    }

    #[test]
    fn burn_beats_concurrent_pin() -> Result<()> {
        let a = ScripDoc::new();
        let b = ScripDoc::new();
        let item = a.add_item(&new_id(), ItemKind::Text, &cid(1), "a", NOW)?;
        sync(&a, &b)?;
        a.burn(&item.id)?;
        b.set_pinned(&item.id, true)?;
        sync(&a, &b)?;
        for doc in [&a, &b] {
            let seen = doc.item(&item.id)?;
            assert_eq!(seen.status, ItemStatus::Burned);
            assert!(!seen.pinned);
        }
        Ok(())
    }

    #[test]
    fn scratchpad_is_capped() {
        let doc = ScripDoc::new();
        assert!(doc.set_scratchpad(&"x".repeat(MAX_SCRATCHPAD + 1)).is_err());
    }

    #[test]
    fn snapshot_round_trip_and_garbage_input() -> Result<()> {
        let doc = ScripDoc::new();
        doc.set_scratchpad("persist me")?;
        let item = doc.add_item(&new_id(), ItemKind::Text, &cid(1), "a", NOW)?;
        let restored = ScripDoc::from_snapshot(&doc.snapshot()?)?;
        assert_eq!(restored.scratchpad(), "persist me");
        assert_eq!(restored.item(&item.id)?, item);
        assert!(ScripDoc::from_snapshot(b"garbage").is_err());
        assert!(doc.apply_updates(b"garbage").is_err());
        assert!(matches!(
            doc.updates_since(b"\xff"),
            Err(CoreError::Invalid(_))
        ));
        assert!(ScripDoc::new().apply_updates(&doc.updates_since(&[])?)?);
        Ok(())
    }

    #[test]
    fn apply_reports_no_change_for_duplicate_updates() -> Result<()> {
        let a = ScripDoc::new();
        let b = ScripDoc::new();
        a.add_item(&new_id(), ItemKind::Text, &cid(1), "a", NOW)?;
        let updates = a.updates_since(&b.version_vector())?;
        assert!(b.apply_updates(&updates)?);
        assert!(!b.apply_updates(&updates)?);
        Ok(())
    }

    #[test]
    fn poisoned_device_slot_is_replaced_and_case_variants_ignored() -> Result<()> {
        let honest = ScripDoc::new();
        let rogue = ScripDoc::new();
        let id = hex::encode([0xAB; 32]);
        // The rogue writes a scalar where the device map belongs, plus an uppercase variant.
        rogue.doc.get_map(DEVICES).insert(&id, 7).map_err(crdt)?;
        rogue
            .doc
            .get_map(DEVICES)
            .insert(&id.to_ascii_uppercase(), LoroValue::Null)
            .map_err(crdt)?;
        rogue.doc.commit();
        sync(&rogue, &honest)?;
        assert!(!honest.is_device(&id));
        honest.add_device(&id.to_ascii_uppercase(), "me", NOW)?;
        assert!(honest.is_device(&id));
        assert_eq!(honest.devices().len(), 1);
        assert_eq!(honest.devices()[0].node_id, id);
        Ok(())
    }

    #[test]
    fn ledger_entries_are_keyed_bounded_and_unverified() -> Result<()> {
        let doc = ScripDoc::new();
        let (id, other) = ("a".repeat(64), "b".repeat(64));
        let entry = "ab".repeat(10);
        doc.add_removal(&id, &entry)?;
        let before = doc.version_vector();
        // Writing the same record again changes nothing.
        doc.add_removal(&id, &entry.to_ascii_uppercase())?;
        assert_eq!(doc.version_vector(), before);
        doc.add_admission(&other, &"cd".repeat(4))?;
        // The document only stores; the engine decides what a record is worth.
        assert_eq!(doc.removal_entries(), vec![entry.clone()]);
        assert_eq!(doc.admission_entries(), vec!["cd".repeat(4)]);
        assert!(doc.has_removal(&id, &entry) && !doc.has_removal(&other, &entry));
        // An entry overwritten with something else no longer counts as held.
        doc.add_removal(&id, &"ff".repeat(10))?;
        assert!(!doc.has_removal(&id, &entry));
        doc.add_removal(&id, &entry)?;
        assert!(doc.add_removal(&id, "zz").is_err());
        assert!(doc.add_removal(&id, "").is_err());
        assert!(doc.add_removal("not-an-id", "ab").is_err());
        assert!(
            doc.add_admission(
                &other,
                &"ab".repeat(scrip_proto::admission::MAX_ADMISSION_RECORD_LEN + 1)
            )
            .is_err()
        );
        let before = doc.state_digest();
        doc.add_admission(&"c".repeat(64), &"ef".repeat(4))?;
        assert_ne!(doc.state_digest(), before);
        Ok(())
    }

    #[test]
    fn long_device_names_are_cut_on_a_char_boundary() -> Result<()> {
        let doc = ScripDoc::new();
        let id = hex::encode([1; 32]);
        doc.add_device(&id, &"é".repeat(100), NOW)?;
        let name = &doc.devices()[0].name;
        assert!(name.len() <= MAX_DEVICE_NAME && name.chars().all(|c| c == 'é'));
        Ok(())
    }

    #[test]
    fn causally_incomplete_updates_are_rejected() -> Result<()> {
        let source = ScripDoc::new();
        source.set_scratchpad("one")?;
        let after_first = source.version_vector();
        source.set_scratchpad("one two")?;
        // Only the second change, without the first it depends on.
        let gap = source.updates_since(&after_first)?;
        let fresh = ScripDoc::new();
        assert!(fresh.apply_updates_tracking_burns(&gap).is_err());
        Ok(())
    }

    #[test]
    fn burn_scan_windows_cover_large_and_straddling_imports() -> Result<()> {
        let source = ScripDoc::new();
        let mut expected = Vec::new();
        for round in 0..3 {
            for n in 0..400 {
                let item = source.add_item(&new_id(), ItemKind::Text, &cid(1), "a", NOW + n)?;
                if n % 97 == 0 {
                    source.burn(&item.id)?;
                    expected.push(item.id);
                }
            }
            // One large change that straddles 10 000-op window boundaries.
            source.set_scratchpad(&"x".repeat(12_000 * (round + 1)))?;
        }
        let fresh = ScripDoc::new();
        let (changed, mut burned) =
            fresh.apply_updates_tracking_burns(&source.updates_since(&[])?)?;
        assert!(changed);
        burned.sort();
        burned.dedup();
        expected.sort();
        assert_eq!(burned, expected);
        Ok(())
    }
}
