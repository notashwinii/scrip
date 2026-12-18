//! The membership ledger: who is in the mesh, computed only from signed records.
//!
//! The replicated `devices` map is display metadata (names). Membership, signer eligibility and
//! old-epoch login all come from this ledger, which a device keeps locally (append-only in
//! SQLite) and rebuilds deterministically:
//!
//! - **Checkpoint.** Where the ledger starts: an epoch, its chain hash and secret hash, the
//!   members and the devices already removed at that point. The first device of a mesh starts
//!   at epoch 0 with itself; a joiner takes its inviter's checkpoint (the person approved that
//!   inviter, which hands over the secret anyway); a database from before signed membership
//!   starts from a one-time snapshot of the devices it listed (`legacy_members`).
//! - **Admissions** ([`scrip_proto::admission`]). A member admits a device in an epoch, bound to
//!   that epoch's chain hash and secret hash. Within an epoch, members are the epoch's base set
//!   plus every device admitted by a member, repeated until nothing changes. A removed device
//!   can never be admitted again.
//! - **Removal chain** ([`scrip_proto::removal`]). Each record extends the chain hash of the
//!   epoch before it and commits to the complete surviving set. Once a record is adopted for an
//!   epoch, the members of that epoch are exactly its surviving set plus later admissions, so a
//!   device a removed member admitted without anyone else seeing it is not carried forward.
//!
//! # Choosing a record for an epoch
//!
//! A record is a *candidate* for epoch `e` when it extends the adopted epoch `e - 1` (chain
//! hash and secret hash), its signer and (for a removal) its target were members at `e - 1`,
//! and every device it keeps was a member at `e - 1`. A device removed at another epoch has its
//! records dropped on arrival, so it can answer the record that removes it (same epoch) but
//! nothing it signs for any other epoch counts, and it cannot backdate history. None of this
//! depends on which device asks: every device judges an epoch over the same candidates.
//!
//! A signer with two records on the same parent *equivocated*: its records never win and remove
//! no one, and it is removed itself. An epoch with an equivocating signer always adopts **no**
//! secret: it is kept as a contest carrying the winning record (when one is clean) and every
//! equivocator's records, so the proof travels with the chain and every device removes the same
//! signers, whatever order the records arrived in. Among the other candidates, a record whose
//! signer is the target of another candidate is *contested*. If some are clean, the clean record
//! with the lowest signer id (then target, then record id) wins. If none is clean (two members
//! removing each other, or a cycle), every candidate is carried and every contested signer is
//! removed; either way the chain hash becomes [`contest_hash`] of the carried records, and the
//! lowest remaining member rotates the survivors to a fresh secret with a recovery record
//! ([`Ledger::recovery_due`]). A device never adopts a secret chosen by a member that was being
//! removed in the same epoch.
//!
//! The adopted chain is persisted, and every adopted epoch is judged again whenever a new
//! candidate for it arrives; when the decision changes, the device re-bases (it drops its chain
//! and secrets from that epoch, judges the epoch again without them, and continues from the new
//! decision). If the decision takes this device out of the mesh (it is the target, a contested
//! signer, or not in the surviving set and not admitted again), the device stops before that
//! epoch instead: it never falls back to a record that lost ([`Ledger::is_stopped`]).
//!
//! Everything here is pure and deterministic: the same checkpoint and records give the same
//! members whatever the replicated `devices` map says, and the same outcome whatever order the
//! records arrived in, as long as no device removed at an earlier epoch signs for a later one.

use std::collections::{BTreeMap, BTreeSet};

use scrip_proto::admission::MAX_ADMISSION_RECORDS;
use scrip_proto::frames::LedgerCheckpoint;
use scrip_proto::removal::{
    KIND_RECOVER, MAX_MESH_DEVICES, MAX_REMOVAL_EPOCH, MAX_REMOVAL_RECORDS, contest_hash,
};
use scrip_proto::{AdmissionRecord, RemovalRecord};
use serde::{Deserialize, Serialize};

/// A device id (its Ed25519 public key).
pub type DeviceId = [u8; 32];
/// A record id (BLAKE3 of the record's encoding).
pub type RecordId = [u8; 32];

/// Most epochs kept after the checkpoint; older ones are folded into it. A device further
/// behind than this cannot catch up and has to pair again (the same bound as secret history).
pub const MAX_CHAIN_EPOCHS: usize = scrip_proto::frames::MAX_ROTATION_STEPS;
/// Most admission records stored: a backstop above what the storage rules allow (at most
/// [`MAX_MESH_DEVICES`] admissions per epoch of the chain window), so it never turns away a
/// record that matters.
pub const MAX_STORED_ADMISSIONS: usize = MAX_MESH_DEVICES * (MAX_CHAIN_EPOCHS + 2);
/// Most removal records stored: a backstop above what the storage rules allow (one per member
/// per adopted parent in the chain window).
pub const MAX_STORED_REMOVALS: usize = MAX_MESH_DEVICES * (MAX_CHAIN_EPOCHS + 2);
/// Most records held while waiting for what they depend on (memory only).
const MAX_PENDING: usize = 512;
/// Most records held from devices this ledger does not know yet (memory only).
const MAX_STRANGERS: usize = 64;
/// Most records kept per signer and parent: two prove the signer equivocated.
const MAX_PER_PARENT: usize = 2;
/// Most removed devices a checkpoint hands to a joiner. Locally the set is never trimmed.
pub const MAX_REVOKED: usize = scrip_proto::frames::MAX_REVOKED_DEVICES;

/// One adopted epoch of the chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Node {
    /// A removal (or recovery) record won the epoch and its secret is the epoch's secret.
    Record(RecordId),
    /// Every candidate was contested: no secret, these records' signers are removed.
    Contest(Vec<RecordId>),
}

/// The ledger's starting point (see the module docs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub epoch: u64,
    pub chain_hash: [u8; 32],
    pub secret_hash: [u8; 32],
    pub members: BTreeSet<DeviceId>,
    pub revoked: BTreeSet<DeviceId>,
}

impl Checkpoint {
    /// The start of a new mesh (or a database from before signed membership): epoch 0.
    pub fn genesis(members: BTreeSet<DeviceId>, secret_hash: [u8; 32]) -> Self {
        Self {
            epoch: 0,
            chain_hash: [0; 32],
            secret_hash,
            members,
            revoked: BTreeSet::new(),
        }
    }

    pub fn to_wire(&self) -> LedgerCheckpoint {
        LedgerCheckpoint {
            epoch: self.epoch,
            chain_hash: self.chain_hash,
            secret_hash: self.secret_hash,
            members: self.members.iter().copied().collect(),
            revoked: self.revoked.iter().take(MAX_REVOKED).copied().collect(),
        }
    }

    /// A checkpoint received from an inviter, or `None` if it is malformed.
    pub fn from_wire(wire: &LedgerCheckpoint) -> Option<Self> {
        let members: BTreeSet<DeviceId> = wire.members.iter().copied().collect();
        let revoked: BTreeSet<DeviceId> = wire.revoked.iter().copied().collect();
        (!members.is_empty()
            && members.len() <= MAX_MESH_DEVICES
            && revoked.len() <= MAX_REVOKED
            && members.is_disjoint(&revoked)
            && wire.epoch < MAX_REMOVAL_EPOCH)
            .then_some(Self {
                epoch: wire.epoch,
                chain_hash: wire.chain_hash,
                secret_hash: wire.secret_hash,
                members,
                revoked,
            })
    }
}

/// What one adopted epoch derives to.
#[derive(Clone, Debug)]
struct Step {
    epoch: u64,
    chain_hash: [u8; 32],
    /// Hash of the epoch's secret (a contested epoch keeps the previous one).
    secret_hash: [u8; 32],
    /// Members of the epoch: its base set plus admissions.
    active: BTreeSet<DeviceId>,
    /// Devices removed by this epoch's node (removal target, or contested signers).
    revoked_here: BTreeSet<DeviceId>,
}

/// What a merge stored, for persistence.
#[derive(Default, Debug)]
pub struct Merged {
    pub admissions: Vec<AdmissionRecord>,
    pub removals: Vec<RemovalRecord>,
    /// The adopted chain changed (possibly a re-base).
    pub chain_changed: bool,
}

impl Merged {
    pub fn is_empty(&self) -> bool {
        self.admissions.is_empty() && self.removals.is_empty() && !self.chain_changed
    }
}

/// The membership ledger of one device (see the module docs).
#[derive(Clone, Debug)]
pub struct Ledger {
    self_id: DeviceId,
    checkpoint: Checkpoint,
    admissions: BTreeMap<RecordId, AdmissionRecord>,
    removals: BTreeMap<RecordId, RemovalRecord>,
    chain: Vec<Node>,
    /// Derived: `steps[0]` is the checkpoint epoch, `steps[i]` the epoch `checkpoint + i`.
    steps: Vec<Step>,
    /// Derived: every device removed (checkpoint's and the chain's).
    revoked: BTreeSet<DeviceId>,
    /// Derived: the epoch each removed device was removed in.
    revoked_at: BTreeMap<DeviceId, u64>,
    /// Stored admissions by `(device, epoch, chain hash)`, and stored removals counted by
    /// `(signer, epoch, parent)`, for the storage rules.
    admission_keys: BTreeSet<(DeviceId, u64, [u8; 32])>,
    removal_keys: BTreeMap<(DeviceId, u64, [u8; 32]), u8>,
    /// Derived: epochs where a candidate was contested.
    conflicts: BTreeSet<u64>,
    /// Derived: the next epoch's decision would take this device out of the mesh.
    stopped: bool,
    /// Signature-valid records waiting for what they depend on (memory only, bounded).
    pending_admissions: BTreeMap<RecordId, AdmissionRecord>,
    pending_removals: BTreeMap<RecordId, RemovalRecord>,
    /// Signature-valid records from devices this ledger does not know yet (memory only, small).
    strange_admissions: BTreeMap<RecordId, AdmissionRecord>,
    strange_removals: BTreeMap<RecordId, RemovalRecord>,
}

impl Ledger {
    /// A ledger that starts at `checkpoint`, with no records yet.
    pub fn new(self_id: DeviceId, checkpoint: Checkpoint) -> Self {
        let mut ledger = Self {
            self_id,
            checkpoint,
            admissions: BTreeMap::new(),
            removals: BTreeMap::new(),
            chain: Vec::new(),
            steps: Vec::new(),
            revoked: BTreeSet::new(),
            revoked_at: BTreeMap::new(),
            admission_keys: BTreeSet::new(),
            removal_keys: BTreeMap::new(),
            conflicts: BTreeSet::new(),
            stopped: false,
            pending_admissions: BTreeMap::new(),
            pending_removals: BTreeMap::new(),
            strange_admissions: BTreeMap::new(),
            strange_removals: BTreeMap::new(),
        };
        ledger.derive();
        ledger
    }

    /// Rebuilds a ledger from storage: the checkpoint, the adopted chain and the stored records
    /// (re-verified). Nodes whose records are missing are dropped, then the chain advances.
    pub fn restore(
        self_id: DeviceId,
        checkpoint: Checkpoint,
        chain: Vec<Node>,
        admissions: Vec<AdmissionRecord>,
        removals: Vec<RemovalRecord>,
    ) -> Self {
        let mut ledger = Self::new(self_id, checkpoint);
        for record in admissions {
            if record.verify()
                && record.epoch >= ledger.checkpoint.epoch
                && let Ok(id) = record.id()
            {
                ledger.admissions.insert(id, record);
            }
        }
        for record in removals {
            if record.verify()
                && record.epoch > ledger.checkpoint.epoch
                && let Ok(id) = record.id()
            {
                ledger.removals.insert(id, record);
            }
        }
        ledger.rebuild_keys();
        ledger.chain = chain;
        ledger.derive();
        ledger.advance();
        ledger
    }

    pub fn self_id(&self) -> DeviceId {
        self.self_id
    }

    pub fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }

    /// The adopted chain after the checkpoint, oldest first.
    pub fn chain(&self) -> &[Node] {
        &self.chain
    }

    fn tip_step(&self) -> &Step {
        // `derive` always leaves at least the checkpoint's step.
        &self.steps[self.steps.len() - 1]
    }

    fn step(&self, epoch: u64) -> Option<&Step> {
        let index = usize::try_from(epoch.checked_sub(self.checkpoint.epoch)?).ok()?;
        self.steps.get(index)
    }

    /// The latest adopted epoch.
    pub fn tip(&self) -> u64 {
        self.tip_step().epoch
    }

    /// The chain hash of the latest adopted epoch (what a new record or admission extends).
    pub fn tip_chain_hash(&self) -> [u8; 32] {
        self.tip_step().chain_hash
    }

    /// The secret hash of the latest adopted epoch.
    pub fn tip_secret_hash(&self) -> [u8; 32] {
        self.tip_step().secret_hash
    }

    /// Whether the latest adopted epoch was contested (it has no secret of its own).
    pub fn tip_is_contest(&self) -> bool {
        matches!(self.chain.last(), Some(Node::Contest(_)))
    }

    /// The secret hash an adopted epoch's secret must have, if that epoch chose a secret.
    pub fn new_secret_hash(&self, epoch: u64) -> Option<[u8; 32]> {
        if epoch == self.checkpoint.epoch {
            return Some(self.checkpoint.secret_hash);
        }
        match self.node(epoch)? {
            Node::Record(id) => self.removals.get(id).map(|r| r.new_hash),
            Node::Contest(_) => None,
        }
    }

    fn node(&self, epoch: u64) -> Option<&Node> {
        let index =
            usize::try_from(epoch.checked_sub(self.checkpoint.epoch)?.checked_sub(1)?).ok()?;
        self.chain.get(index)
    }

    /// The record adopted for `epoch`, if one won it.
    pub fn record_at(&self, epoch: u64) -> Option<&RemovalRecord> {
        match self.node(epoch)? {
            Node::Record(id) => self.removals.get(id),
            Node::Contest(_) => None,
        }
    }

    /// Current members (this device included when it is one).
    pub fn members(&self) -> &BTreeSet<DeviceId> {
        &self.tip_step().active
    }

    pub fn is_member(&self, id: &DeviceId) -> bool {
        self.members().contains(id)
    }

    /// Every device removed from this mesh. A removed device is never admitted again.
    pub fn revoked(&self) -> &BTreeSet<DeviceId> {
        &self.revoked
    }

    pub fn is_revoked(&self, id: &DeviceId) -> bool {
        self.revoked.contains(id)
    }

    /// Adopted epochs where some candidate was contested (a counter-removal happened).
    pub fn conflicts(&self) -> &BTreeSet<u64> {
        &self.conflicts
    }

    /// Every stored admission record.
    pub fn admissions(&self) -> impl Iterator<Item = &AdmissionRecord> {
        self.admissions.values()
    }

    /// Every stored removal record.
    pub fn removals(&self) -> impl Iterator<Item = &RemovalRecord> {
        self.removals.values()
    }

    /// The records of the adopted chain, oldest first (contested epochs list all their records).
    pub fn chain_records(&self) -> Vec<RemovalRecord> {
        let mut out = Vec::new();
        for node in &self.chain {
            let ids: &[RecordId] = match node {
                Node::Record(id) => std::slice::from_ref(id),
                Node::Contest(ids) => ids,
            };
            out.extend(ids.iter().filter_map(|id| self.removals.get(id).cloned()));
        }
        out
    }

    /// What to hand a peer: every record the adopted chain rests on, then other stored removals
    /// (newest first). Admissions are only those a replay of the retained chain needs: of
    /// current members, of every signer, target and survivor of an adopted record, and of
    /// their admitters, current members and newest epochs first. Bounded by the frame limits, so
    /// padding can never push a real revocation or a current member out.
    pub fn export(&self) -> (Vec<AdmissionRecord>, Vec<RemovalRecord>) {
        // Newest chain records first, so a truncation keeps the tip.
        let mut removals = self.chain_records();
        removals.reverse();
        let on_chain: BTreeSet<RecordId> = removals.iter().filter_map(|r| r.id().ok()).collect();
        let mut rest: Vec<&RemovalRecord> = self
            .removals
            .iter()
            .filter(|(id, _)| !on_chain.contains(*id))
            .map(|(_, r)| r)
            .collect();
        rest.sort_by_key(|r| std::cmp::Reverse(r.epoch));
        removals.extend(rest.into_iter().cloned());
        removals.truncate(MAX_REMOVAL_RECORDS);
        (self.needed_admissions(None), removals)
    }

    /// The admissions a replay of the retained chain needs (see [`Ledger::export`]), with
    /// `first`'s own admissions ahead of everything else (a joiner being handed the ledger).
    pub fn needed_admissions(&self, first: Option<&DeviceId>) -> Vec<AdmissionRecord> {
        let mut referenced: BTreeSet<DeviceId> = self.members().clone();
        for record in self.chain_records() {
            referenced.insert(record.signer);
            if record.is_remove() {
                referenced.insert(record.target);
            }
            referenced.extend(record.surviving.iter().copied());
        }
        // Follow admitters: an admission counts only if its admitter was a member then.
        loop {
            let before = referenced.len();
            for record in self.admissions.values() {
                if referenced.contains(&record.device) {
                    referenced.insert(record.admitted_by);
                }
            }
            if referenced.len() == before {
                break;
            }
        }
        let members = self.members();
        let mut needed: Vec<&AdmissionRecord> = self
            .admissions
            .values()
            .filter(|a| referenced.contains(&a.device))
            .collect();
        needed.sort_by_key(|a| {
            (
                Some(&a.device) != first,
                !members.contains(&a.device),
                std::cmp::Reverse(a.epoch),
            )
        });
        needed
            .into_iter()
            .take(MAX_ADMISSION_RECORDS)
            .cloned()
            .collect()
    }

    /// Merges signature-checked records from anywhere (a peer's ledger, the CRDT, a spool
    /// notice). Records whose signer is not a member where they apply, or that reach beyond the
    /// next epoch, wait (bounded, in memory) until what they depend on arrives; nothing else is
    /// stored. Returns what was stored and whether the chain changed.
    pub fn merge(&mut self, admissions: &[AdmissionRecord], removals: &[RemovalRecord]) -> Merged {
        for record in admissions {
            if record.verify()
                && let Ok(id) = record.id()
                && !self.admissions.contains_key(&id)
            {
                self.strange_admissions.insert(id, record.clone());
            }
        }
        for record in removals {
            if record.verify()
                && let Ok(id) = record.id()
                && !self.removals.contains_key(&id)
            {
                self.strange_removals.insert(id, record.clone());
            }
        }
        self.promote_strangers();
        let before = self.chain.clone();
        let mut merged = Merged::default();
        // Advance at least once: a waiting record (a re-admission of this device, say) can make
        // a stored one adoptable.
        self.advance();
        loop {
            self.promote_strangers();
            let mut progress = false;
            let waiting: Vec<(RecordId, AdmissionRecord)> = self
                .pending_admissions
                .iter()
                .map(|(id, r)| (*id, r.clone()))
                .collect();
            for (id, record) in waiting {
                match self.admission_fate(&record) {
                    Fate::Store => {
                        self.pending_admissions.remove(&id);
                        self.admission_keys.insert((
                            record.device,
                            record.epoch,
                            record.prev_chain_hash,
                        ));
                        self.admissions.insert(id, record.clone());
                        merged.admissions.push(record);
                        progress = true;
                    }
                    Fate::Drop => {
                        self.pending_admissions.remove(&id);
                    }
                    Fate::Wait => {}
                }
            }
            let waiting: Vec<(RecordId, RemovalRecord)> = self
                .pending_removals
                .iter()
                .map(|(id, r)| (*id, r.clone()))
                .collect();
            for (id, record) in waiting {
                match self.removal_fate(&record) {
                    Fate::Store => {
                        self.pending_removals.remove(&id);
                        *self
                            .removal_keys
                            .entry((record.signer, record.epoch, record.prev_chain_hash))
                            .or_default() += 1;
                        self.removals.insert(id, record.clone());
                        merged.removals.push(record);
                        progress = true;
                    }
                    Fate::Drop => {
                        self.pending_removals.remove(&id);
                    }
                    Fate::Wait => {}
                }
            }
            if !progress {
                break;
            }
            self.derive();
            self.advance();
        }
        merged.chain_changed = self.chain != before;
        merged
    }

    /// Rebuilds the per-key counts storage rules use (after a restore or a fold).
    fn rebuild_keys(&mut self) {
        self.admission_keys = self
            .admissions
            .values()
            .map(|a| (a.device, a.epoch, a.prev_chain_hash))
            .collect();
        self.removal_keys.clear();
        for r in self.removals.values() {
            *self
                .removal_keys
                .entry((r.signer, r.epoch, r.prev_chain_hash))
                .or_default() += 1;
        }
    }

    /// Devices whose records are worth waiting for: members at some adopted epoch, and devices
    /// admitted by one (followed through waiting admissions too). A removed device is never
    /// known: its records go to the strangers' pool, and only a removal it signed for the epoch
    /// it was removed in is still judged.
    fn known_signers(&self) -> BTreeSet<DeviceId> {
        let mut known: BTreeSet<DeviceId> = self
            .steps
            .iter()
            .flat_map(|s| s.active.iter().copied())
            .collect();
        known.extend(self.admissions.values().map(|a| a.device));
        for revoked in &self.revoked {
            known.remove(revoked);
        }
        let mut by_admitter: BTreeMap<DeviceId, Vec<DeviceId>> = BTreeMap::new();
        for record in self.pending_admissions.values() {
            if !self.revoked.contains(&record.device) {
                by_admitter
                    .entry(record.admitted_by)
                    .or_default()
                    .push(record.device);
            }
        }
        let mut frontier: Vec<DeviceId> = known.iter().copied().collect();
        while let Some(admitter) = frontier.pop() {
            for device in by_admitter.remove(&admitter).unwrap_or_default() {
                if known.insert(device) {
                    frontier.push(device);
                }
            }
        }
        known
    }

    /// Whether `record` could extend some epoch this ledger knows of: its parent is an adopted
    /// step or a stored or waiting record one epoch earlier. Anything else can never be adopted
    /// and is not worth waiting for.
    fn plausibly_linked(&self, record: &RemovalRecord) -> bool {
        let parent_epoch = record.epoch - 1;
        if let Some(step) = self.step(parent_epoch)
            && step.chain_hash == record.prev_chain_hash
            && step.secret_hash == record.prev_hash
        {
            return true;
        }
        self.removals
            .iter()
            .chain(self.pending_removals.iter())
            .any(|(id, parent)| {
                parent.epoch == parent_epoch
                    && *id == record.prev_chain_hash
                    && parent.new_hash == record.prev_hash
            })
    }

    /// Moves records whose signer became known from the strangers' pool into the waiting queue,
    /// and keeps the strangers' pool small. A stranger's flood can only push out other
    /// strangers, never a known member's waiting record; a removal is queued only if it links
    /// to something this ledger knows, and at most two per signer and parent.
    fn promote_strangers(&mut self) {
        loop {
            let known = self.known_signers();
            let mut moved = false;
            let ready: Vec<RecordId> = self
                .strange_admissions
                .iter()
                .filter(|(_, r)| known.contains(&r.admitted_by))
                .map(|(id, _)| *id)
                .collect();
            for id in ready {
                if let Some(record) = self.strange_admissions.remove(&id) {
                    if self.pending_admissions.len() >= MAX_PENDING {
                        self.pending_admissions.pop_first();
                    }
                    self.pending_admissions.insert(id, record);
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
        let known = self.known_signers();
        let eligible = |r: &RemovalRecord| {
            known.contains(&r.signer) || self.revoked_at.get(&r.signer) == Some(&r.epoch)
        };
        let ready: Vec<RecordId> = self
            .strange_removals
            .iter()
            .filter(|(_, r)| {
                eligible(r) && (r.epoch <= self.checkpoint.epoch || self.plausibly_linked(r))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in ready {
            let Some(record) = self.strange_removals.remove(&id) else {
                continue;
            };
            if record.epoch <= self.checkpoint.epoch {
                continue;
            }
            let queued = self
                .pending_removals
                .values()
                .filter(|r| {
                    r.signer == record.signer
                        && r.epoch == record.epoch
                        && r.prev_chain_hash == record.prev_chain_hash
                })
                .count();
            if queued >= MAX_PER_PARENT {
                continue;
            }
            if self.pending_removals.len() >= MAX_PENDING {
                self.pending_removals.pop_first();
            }
            self.pending_removals.insert(id, record);
        }
        // What stays is a stranger's record, or a known member's whose parent has not arrived
        // yet (a long chain arriving at once). Only strangers' records are held to the small
        // bound; a known member's wait up to the queue's bound, the busiest signer's going first.
        while self.strange_admissions.len() > MAX_STRANGERS {
            self.strange_admissions.pop_first();
        }
        loop {
            let strangers: Vec<RecordId> = self
                .strange_removals
                .iter()
                .filter(|(_, r)| !eligible(r))
                .map(|(id, _)| *id)
                .collect();
            if strangers.len() <= MAX_STRANGERS {
                break;
            }
            if let Some(id) = strangers.first() {
                self.strange_removals.remove(id);
            }
        }
        while self.strange_removals.len() > MAX_PENDING + MAX_STRANGERS {
            let mut counts: BTreeMap<DeviceId, usize> = BTreeMap::new();
            for r in self.strange_removals.values() {
                *counts.entry(r.signer).or_default() += 1;
            }
            let Some(busiest) = counts.into_iter().max_by_key(|(_, n)| *n).map(|(s, _)| s) else {
                break;
            };
            let Some(id) = self
                .strange_removals
                .iter()
                .find(|(_, r)| r.signer == busiest)
                .map(|(id, _)| *id)
            else {
                break;
            };
            self.strange_removals.remove(&id);
        }
    }

    /// Whether an admission can be stored now, must wait, or is worthless.
    fn admission_fate(&self, record: &AdmissionRecord) -> Fate {
        if self.admissions.len() >= MAX_STORED_ADMISSIONS
            || record.epoch < self.checkpoint.epoch
            || record.epoch > self.tip().saturating_add(MAX_CHAIN_EPOCHS as u64)
            || self.revoked.contains(&record.admitted_by)
        {
            return Fate::Drop;
        }
        if record.is_genesis() {
            // Only the starting members' own genesis records mean anything; keep those for
            // handing on, drop any other.
            return if record.epoch == self.checkpoint.epoch
                && self.checkpoint.epoch == 0
                && self.checkpoint.members.contains(&record.device)
            {
                Fate::Store
            } else {
                Fate::Drop
            };
        }
        let Some(step) = self.step(record.epoch) else {
            return Fate::Wait;
        };
        if self.revoked.contains(&record.device) {
            return Fate::Drop;
        }
        if step.chain_hash != record.prev_chain_hash || step.secret_hash != record.epoch_secret_hash
        {
            // Bound to another branch of this epoch: useful only if this device re-bases.
            return Fate::Wait;
        }
        // One admission per device and epoch is enough, and an epoch that is already full
        // admits no one new: a member cannot pad storage with admissions that change nothing.
        if (step.active.len() >= MAX_MESH_DEVICES && !step.active.contains(&record.device))
            || self
                .admission_keys
                .contains(&(record.device, record.epoch, record.prev_chain_hash))
        {
            return Fate::Drop;
        }
        // An admission into an epoch already closed counts only from a current member: a removed
        // device cannot pad storage with admissions into the epochs it was still a member in.
        let signer_ok = if record.epoch < self.tip() {
            self.is_member(&record.admitted_by)
        } else {
            step.active.contains(&record.admitted_by)
        };
        if signer_ok {
            Fate::Store
        } else if self.revoked.contains(&record.admitted_by) {
            Fate::Drop
        } else {
            Fate::Wait
        }
    }

    /// Whether a removal record can be stored now, must wait, or is worthless.
    fn removal_fate(&self, record: &RemovalRecord) -> Fate {
        if self.removals.len() >= MAX_STORED_REMOVALS
            || record.epoch <= self.checkpoint.epoch
            || record.epoch > self.tip().saturating_add(MAX_CHAIN_EPOCHS as u64)
        {
            return Fate::Drop;
        }
        // A removed device's records are worthless, except one for the epoch it was removed in
        // (judged with the record that removed it); anything later or earlier is backdated.
        if let Some(at) = self.revoked_at.get(&record.signer)
            && *at != record.epoch
        {
            return Fate::Drop;
        }
        let Some(before) = self.step(record.epoch - 1) else {
            return Fate::Wait;
        };
        if !before.active.contains(&record.signer) {
            return if self.revoked.contains(&record.signer) {
                Fate::Drop
            } else {
                Fate::Wait
            };
        }
        // Two records per signer on each parent are enough to prove it equivocated (which
        // removes it); more add nothing, so a flood cannot fill storage.
        if self
            .removal_keys
            .get(&(record.signer, record.epoch, record.prev_chain_hash))
            .is_some_and(|n| *n as usize >= MAX_PER_PARENT)
        {
            return Fate::Drop;
        }
        if before.chain_hash != record.prev_chain_hash || before.secret_hash != record.prev_hash {
            // Extends another branch: useful only if this device re-bases onto it.
            return if self.is_member(&record.signer) {
                Fate::Wait
            } else {
                Fate::Drop
            };
        }
        if record.epoch > self.tip() {
            // The next epoch: only a record that can actually be adopted on the tip.
            return if self.is_candidate(record, self.tip_step(), self.tip_is_contest()) {
                Fate::Store
            } else {
                Fate::Wait
            };
        }
        if self.is_candidate(record, before, self.is_contest_at(record.epoch - 1)) {
            Fate::Store
        } else {
            Fate::Wait
        }
    }

    fn is_contest_at(&self, epoch: u64) -> bool {
        matches!(self.node(epoch), Some(Node::Contest(_)))
    }

    /// The epoch at which the adopted chain removed `id`, if it did.
    pub fn revoked_at(&self, id: &DeviceId) -> Option<u64> {
        self.revoked_at.get(id).copied()
    }

    /// Recomputes every derived value from the checkpoint and the adopted chain, dropping the
    /// chain from the first node whose records are missing.
    fn derive(&mut self) {
        let mut index = self.admission_index();
        let mut revoked = self.checkpoint.revoked.clone();
        let mut revoked_at: BTreeMap<DeviceId, u64> = self
            .checkpoint
            .revoked
            .iter()
            .map(|id| (*id, self.checkpoint.epoch))
            .collect();
        let first_active = self.closure(
            &mut index,
            self.checkpoint.members.clone(),
            self.checkpoint.epoch,
            self.checkpoint.chain_hash,
            self.checkpoint.secret_hash,
            &revoked,
        );
        let mut steps = vec![Step {
            epoch: self.checkpoint.epoch,
            chain_hash: self.checkpoint.chain_hash,
            secret_hash: self.checkpoint.secret_hash,
            active: first_active,
            revoked_here: BTreeSet::new(),
        }];
        let mut kept = 0;
        for node in &self.chain {
            let prev = &steps[steps.len() - 1];
            let epoch = prev.epoch + 1;
            let equivocators = self.equivocators(epoch, prev);
            let derived = match node {
                Node::Record(id) => self.removals.get(id).map(|record| {
                    let mut revoked_here = equivocators.clone();
                    if record.is_remove() {
                        revoked_here.insert(record.target);
                    }
                    (
                        record.surviving.iter().copied().collect::<BTreeSet<_>>(),
                        *id,
                        record.new_hash,
                        revoked_here,
                    )
                }),
                Node::Contest(ids) => {
                    let records: Option<Vec<&RemovalRecord>> =
                        ids.iter().map(|id| self.removals.get(id)).collect();
                    records.map(|records| {
                        (
                            prev.active.clone(),
                            contest_hash(ids),
                            prev.secret_hash,
                            contest_removes(&records, &equivocators),
                        )
                    })
                }
            };
            let Some((base, chain_hash, secret_hash, revoked_here)) = derived else {
                break;
            };
            for id in &revoked_here {
                revoked_at.entry(*id).or_insert(epoch);
            }
            // Revocation is a fixed point: everything removed so far, this epoch included,
            // decides which of a surviving set are still members, so a device an earlier epoch
            // removed never comes back through a later record that still names it.
            revoked.extend(revoked_here.iter().copied());
            let base: BTreeSet<DeviceId> = base
                .into_iter()
                .filter(|id| !revoked.contains(id))
                .collect();
            let active = self.closure(&mut index, base, epoch, chain_hash, secret_hash, &revoked);
            steps.push(Step {
                epoch,
                chain_hash,
                secret_hash,
                active,
                revoked_here,
            });
            kept += 1;
        }
        self.chain.truncate(kept);
        self.steps = steps;
        self.revoked = revoked;
        self.revoked_at = revoked_at;
    }

    /// Signers that stored two different records extending `prev` for `epoch`: an honest device
    /// signs at most one there, so a signer that signed two equivocated and is removed.
    fn equivocators(&self, epoch: u64, prev: &Step) -> BTreeSet<DeviceId> {
        self.removal_keys
            .iter()
            .filter(|((signer, e, parent), n)| {
                *e == epoch
                    && *parent == prev.chain_hash
                    && **n as usize >= MAX_PER_PARENT
                    && prev.active.contains(signer)
            })
            .map(|((signer, _, _), _)| *signer)
            .collect()
    }

    fn admission_index(&self) -> BTreeMap<u64, Vec<&AdmissionRecord>> {
        let mut index: BTreeMap<u64, Vec<&AdmissionRecord>> = BTreeMap::new();
        for record in self.admissions.values() {
            if !record.is_genesis() {
                index.entry(record.epoch).or_default().push(record);
            }
        }
        // When an epoch fills up, the lowest device ids are admitted first, the same everywhere.
        for records in index.values_mut() {
            records.sort_by_key(|r| (r.device, r.admitted_by));
        }
        index
    }

    /// `base` plus every device admitted in `epoch` (bound to its chain and secret hash) by a
    /// member, repeated until nothing changes. Removed devices are never admitted.
    fn closure(
        &self,
        index: &mut BTreeMap<u64, Vec<&AdmissionRecord>>,
        mut active: BTreeSet<DeviceId>,
        epoch: u64,
        chain_hash: [u8; 32],
        secret_hash: [u8; 32],
        revoked: &BTreeSet<DeviceId>,
    ) -> BTreeSet<DeviceId> {
        let Some(records) = index.get(&epoch) else {
            return active;
        };
        loop {
            let mut changed = false;
            for record in records {
                if active.len() >= MAX_MESH_DEVICES {
                    return active;
                }
                if record.prev_chain_hash == chain_hash
                    && record.epoch_secret_hash == secret_hash
                    && active.contains(&record.admitted_by)
                    && !revoked.contains(&record.device)
                    && active.insert(record.device)
                {
                    changed = true;
                }
            }
            if !changed {
                return active;
            }
        }
    }

    /// Whether `record` can be adopted on top of the step for `epoch - 1` (see the module docs).
    /// Nothing here depends on which device asks, so every device judges an epoch over the same
    /// candidates.
    fn is_candidate(&self, record: &RemovalRecord, prev: &Step, prev_is_contest: bool) -> bool {
        record.epoch == prev.epoch + 1
            && record.prev_chain_hash == prev.chain_hash
            && record.prev_hash == prev.secret_hash
            && prev.active.contains(&record.signer)
            && record.surviving.iter().all(|id| prev.active.contains(id))
            && if record.kind == KIND_RECOVER {
                prev_is_contest
            } else {
                prev.active.contains(&record.target)
            }
    }

    /// Whether this device is admitted again in the epoch `record` opens.
    fn readmitted_after(&self, record: &RemovalRecord) -> bool {
        let Ok(id) = record.id() else {
            return false;
        };
        self.admissions
            .values()
            .chain(self.pending_admissions.values())
            .any(|a| {
                a.device == self.self_id
                    && a.epoch == record.epoch
                    && a.prev_chain_hash == id
                    && a.epoch_secret_hash == record.new_hash
                    && record.keeps(&a.admitted_by)
            })
    }

    /// The candidates for the epoch after `steps[k]`: stored records that extend it from a
    /// signer that was a member there. A record from a signer removed at another epoch is never
    /// stored in the first place ([`Ledger::removal_fate`]), so a removed device cannot backdate
    /// history; a record stored before its signer was removed later stays a candidate, so a
    /// removal never undoes the epochs before it.
    fn candidates_at(
        &self,
        k: usize,
        by_epoch: &BTreeMap<u64, Vec<(RecordId, RemovalRecord)>>,
    ) -> Vec<(RecordId, RemovalRecord)> {
        let Some(prev) = self.steps.get(k) else {
            return Vec::new();
        };
        let epoch = prev.epoch + 1;
        let prev_is_contest = k > 0 && matches!(self.chain.get(k - 1), Some(Node::Contest(_)));
        by_epoch
            .get(&epoch)
            .map(|list| {
                list.iter()
                    .filter(|(_, r)| self.is_candidate(r, prev, prev_is_contest))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Adopts the best chain from the stored records: re-judges every adopted epoch over its
    /// candidates (re-basing when the decision changes), then extends the tip as far as records
    /// allow. Stops, without adopting anything, before an epoch whose decision would take this
    /// device out of the mesh (it never falls back to a record that lost). Folds epochs older
    /// than [`MAX_CHAIN_EPOCHS`] into the checkpoint.
    fn advance(&mut self) {
        let mut by_epoch: BTreeMap<u64, Vec<(RecordId, RemovalRecord)>> = BTreeMap::new();
        for (id, record) in &self.removals {
            by_epoch
                .entry(record.epoch)
                .or_default()
                .push((*id, record.clone()));
        }
        let mut conflicts = BTreeSet::new();
        let mut stopped = false;
        let mut k = 0usize;
        while let Some(prev) = self.steps.get(k).cloned() {
            let epoch = prev.epoch + 1;
            if epoch >= MAX_REMOVAL_EPOCH {
                break;
            }
            let mut candidates = self.candidates_at(k, &by_epoch);
            if candidates.is_empty() {
                if self.chain.len() > k {
                    self.chain.truncate(k);
                    self.derive();
                }
                break;
            }
            let equivocators = self.equivocators(epoch, &prev);
            let (mut decision, mut contested) = decide(&candidates, &equivocators);
            let current = self.chain.get(k).cloned();
            if current.as_ref() != Some(&decision) {
                // The later epochs (and what they removed) go with the old decision: judge the
                // epoch again with them gone, so the outcome is the same on every device.
                self.chain.truncate(k);
                self.derive();
                candidates = self.candidates_at(k, &by_epoch);
                if candidates.is_empty() {
                    break;
                }
                (decision, contested) = decide(&candidates, &equivocators);
                self.chain.push(decision.clone());
                self.derive();
                if self.chain.len() <= k {
                    break;
                }
            }
            if self.removes_self(k, &decision) {
                // Shown as a conflict: this device learns that the mesh moved on without it.
                conflicts.insert(epoch);
                self.chain.truncate(k);
                self.derive();
                stopped = true;
                break;
            }
            if contested {
                conflicts.insert(epoch);
            }
            k += 1;
        }
        self.conflicts = conflicts;
        self.stopped = stopped;
        self.fold();
    }

    /// Whether the mesh has decided an epoch that takes this device out: it stays at the epoch
    /// before and must not sign anything more (it is no longer a member anywhere else).
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Whether adopting `decision` (already derived as `steps[k + 1]`) takes this device out of
    /// the mesh it was a member of, with no re-admission waiting.
    fn removes_self(&self, k: usize, decision: &Node) -> bool {
        let (Some(prev), Some(next)) = (self.steps.get(k), self.steps.get(k + 1)) else {
            return false;
        };
        if !prev.active.contains(&self.self_id) || next.active.contains(&self.self_id) {
            return false;
        }
        match decision {
            Node::Record(id) => self.removals.get(id).is_none_or(|record| {
                record.target == self.self_id
                    || next.revoked_here.contains(&self.self_id)
                    || !self.readmitted_after(record)
            }),
            Node::Contest(_) => true,
        }
    }

    /// Folds adopted epochs beyond [`MAX_CHAIN_EPOCHS`] into the checkpoint.
    fn fold(&mut self) {
        if self.chain.len() <= MAX_CHAIN_EPOCHS {
            return;
        }
        let drop = self.chain.len() - MAX_CHAIN_EPOCHS;
        let Some(step) = self.steps.get(drop).cloned() else {
            return;
        };
        let mut revoked = self.checkpoint.revoked.clone();
        for folded in self.steps.iter().take(drop + 1) {
            revoked.extend(folded.revoked_here.iter().copied());
        }
        self.checkpoint = Checkpoint {
            epoch: step.epoch,
            chain_hash: step.chain_hash,
            secret_hash: step.secret_hash,
            members: step.active.clone(),
            revoked: revoked.difference(&step.active).copied().collect(),
        };
        self.chain.drain(..drop);
        let floor = self.checkpoint.epoch;
        self.removals.retain(|_, r| r.epoch > floor);
        self.admissions
            .retain(|_, a| a.epoch >= floor && !a.is_genesis());
        self.rebuild_keys();
        self.derive();
        self.conflicts.retain(|e| *e > floor);
    }

    /// Who should rotate the survivors of a contested tip to a fresh secret: the lowest member,
    /// and only while nothing has extended the contested epoch yet.
    pub fn recovery_due(&self) -> bool {
        self.tip_is_contest() && self.members().first() == Some(&self.self_id)
    }
}

enum Fate {
    Store,
    Wait,
    Drop,
}

/// Who a contested epoch removes: equivocators (signers with two records), honest signers that
/// another honest record removes, and the targets of honest records nobody contested (a winner
/// that only lost its secret because it kept an equivocator still removes its target).
fn contest_removes(
    records: &[&RemovalRecord],
    equivocators: &BTreeSet<DeviceId>,
) -> BTreeSet<DeviceId> {
    let mut seen = BTreeSet::new();
    let mut equivocated: BTreeSet<DeviceId> = equivocators.clone();
    for r in records {
        if !seen.insert(r.signer) {
            equivocated.insert(r.signer);
        }
    }
    let honest: Vec<&&RemovalRecord> = records
        .iter()
        .filter(|r| !equivocated.contains(&r.signer))
        .collect();
    let targets: BTreeSet<DeviceId> = honest
        .iter()
        .filter(|r| r.is_remove())
        .map(|r| r.target)
        .collect();
    let mut removed = equivocated;
    for r in &honest {
        if targets.contains(&r.signer) {
            removed.insert(r.signer);
        } else if r.is_remove() {
            removed.insert(r.target);
        }
    }
    if removed.is_empty() {
        removed.extend(records.iter().map(|r| r.signer));
    }
    removed
}

/// The decision for one epoch among its candidates, and whether any was contested.
/// `equivocators` signed two records for this epoch: their records never win and remove no
/// one, and they are removed themselves. Of the rest, a record whose signer another candidate
/// removes is contested. The clean record with the lowest signer id (then target, then record
/// id) wins; if none is clean, the epoch is contested and adopts no secret. An equivocator may
/// already hold the secret the winner would adopt, and may be left out of (or re-admitted by)
/// the winner's set, so *any* epoch with an equivocating signer is a contest: it carries the
/// winner and the equivocators' records, so the proof travels with the chain and the outcome
/// never flips back to a record later.
fn decide(
    candidates: &[(RecordId, RemovalRecord)],
    equivocators: &BTreeSet<DeviceId>,
) -> (Node, bool) {
    let honest: Vec<&(RecordId, RemovalRecord)> = candidates
        .iter()
        .filter(|(_, r)| !equivocators.contains(&r.signer))
        .collect();
    let targets: BTreeSet<DeviceId> = honest
        .iter()
        .filter(|(_, r)| r.is_remove())
        .map(|(_, r)| r.target)
        .collect();
    let clean: Vec<&&(RecordId, RemovalRecord)> = honest
        .iter()
        .filter(|(_, r)| !targets.contains(&r.signer))
        .collect();
    let contested = clean.len() < candidates.len();
    match clean
        .into_iter()
        .min_by(|(aid, a), (bid, b)| (a.signer, a.target, aid).cmp(&(b.signer, b.target, bid)))
    {
        // The winner and the proof of equivocation: the epoch adopts no secret after all, and
        // the lowest survivor rotates again without the equivocators.
        Some((id, _)) if !equivocators.is_empty() => {
            let mut ids: Vec<RecordId> = candidates
                .iter()
                .filter(|(rid, r)| rid == id || equivocators.contains(&r.signer))
                .map(|(rid, _)| *rid)
                .collect();
            ids.sort_unstable();
            (Node::Contest(ids), true)
        }
        Some((id, _)) => (Node::Record(*id), contested),
        None => {
            // No clean record: every candidate is carried, equivocators' records included, so
            // a device that holds only some of them still judges the epoch the same way and a
            // recovery proof never rests on a subset of the evidence.
            let mut ids: Vec<RecordId> = candidates.iter().map(|(id, _)| *id).collect();
            ids.sort_unstable();
            (Node::Contest(ids), true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use scrip_proto::removal::{KIND_REMOVE, RemovalDraft, secret_hash};

    /// A device with a fixed key; ids sort by `byte` order only by chance, so tests that care
    /// about order compare ids explicitly.
    struct Dev {
        key: SigningKey,
    }

    impl Dev {
        fn new(byte: u8) -> Self {
            Self {
                key: SigningKey::from_bytes(&[byte; 32]),
            }
        }

        /// One of many distinct devices (beyond the 256 a single byte gives).
        fn numbered(n: u16) -> Self {
            let mut seed = [0x5a; 32];
            seed[..2].copy_from_slice(&n.to_be_bytes());
            Self {
                key: SigningKey::from_bytes(&seed),
            }
        }

        fn id(&self) -> DeviceId {
            self.key.verifying_key().to_bytes()
        }

        fn admit(&self, l: &Ledger, device: DeviceId) -> AdmissionRecord {
            AdmissionRecord::sign(
                &self.key,
                device,
                l.tip(),
                l.tip_secret_hash(),
                l.tip_chain_hash(),
                0,
            )
            .unwrap_or_else(|_| unreachable!())
        }

        fn remove(&self, l: &Ledger, target: DeviceId, secret: u8) -> RemovalRecord {
            let surviving = l
                .members()
                .iter()
                .copied()
                .filter(|d| *d != target)
                .collect();
            self.record(l, KIND_REMOVE, target, surviving, secret)
        }

        fn record(
            &self,
            l: &Ledger,
            kind: u8,
            target: DeviceId,
            surviving: Vec<DeviceId>,
            secret: u8,
        ) -> RemovalRecord {
            self.record_at(
                l.tip(),
                l.tip_chain_hash(),
                l.tip_secret_hash(),
                kind,
                target,
                surviving,
                secret,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn record_at(
            &self,
            prev_epoch: u64,
            prev_chain_hash: [u8; 32],
            prev_hash: [u8; 32],
            kind: u8,
            target: DeviceId,
            surviving: Vec<DeviceId>,
            secret: u8,
        ) -> RemovalRecord {
            RemovalRecord::sign(
                &self.key,
                RemovalDraft {
                    kind,
                    target,
                    epoch: prev_epoch + 1,
                    prev_hash,
                    new_hash: secret_hash(&[secret; 32]),
                    prev_chain_hash,
                    surviving,
                    at_ms: 0,
                },
            )
            .unwrap_or_else(|_| unreachable!())
        }
    }

    impl Ledger {
        fn has_conflict_at(&self, epoch: u64) -> bool {
            self.conflicts.contains(&epoch)
        }
    }

    /// A ledger for `me` whose mesh started with `members`.
    fn ledger(me: &Dev, members: &[&Dev]) -> Ledger {
        Ledger::new(
            me.id(),
            Checkpoint::genesis(
                members.iter().map(|d| d.id()).collect(),
                secret_hash(&[1; 32]),
            ),
        )
    }

    fn set(devices: &[&Dev]) -> BTreeSet<DeviceId> {
        devices.iter().map(|d| d.id()).collect()
    }

    /// Devices sorted by id, so tests can name "the lowest" explicitly.
    fn sorted(mut devices: Vec<Dev>) -> Vec<Dev> {
        devices.sort_by_key(Dev::id);
        devices
    }

    #[test]
    fn admissions_by_members_add_members_and_forged_ones_do_not() {
        let (a, j, f) = (Dev::new(1), Dev::new(2), Dev::new(3));
        let mut l = ledger(&a, &[&a]);
        let admit_j = a.admit(&l, j.id());
        // `f` admitting itself (or anyone) proves nothing: it is not a member.
        let forged = f.admit(&l, Dev::new(4).id());
        let self_genesis = AdmissionRecord::genesis(&f.key, l.tip_secret_hash(), 0)
            .unwrap_or_else(|_| unreachable!());
        let merged = l.merge(&[forged, self_genesis, admit_j], &[]);
        assert_eq!(merged.admissions.len(), 1);
        assert_eq!(l.members(), &set(&[&a, &j]));
        assert!(!l.is_member(&f.id()));
        // A newly admitted member can admit in turn, whatever order the records arrive in.
        let k = Dev::new(5);
        let mut other = ledger(&a, &[&a]);
        let admit_k = j.admit(&l, k.id());
        let admit_j = a.admit(&other, j.id());
        other.merge(&[admit_k], &[]);
        assert!(!other.is_member(&k.id()));
        other.merge(&[admit_j], &[]);
        assert_eq!(other.members(), &set(&[&a, &j, &k]));
    }

    #[test]
    fn a_removal_commits_to_the_survivors_and_drops_a_hidden_sybil() {
        let (a, b, t, f) = (Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4));
        let mut on_a = ledger(&a, &[&a, &b, &t]);
        let mut on_b = ledger(&b, &[&a, &b, &t]);
        // T secretly admits F; only B ever sees it.
        let sybil = t.admit(&on_b, f.id());
        on_b.merge(std::slice::from_ref(&sybil), &[]);
        assert!(on_b.is_member(&f.id()));
        // A, not knowing F, removes T.
        let removal = a.remove(&on_a, t.id(), 9);
        on_a.merge(&[], std::slice::from_ref(&removal));
        on_b.merge(&[], &[removal]);
        for l in [&on_a, &on_b] {
            assert_eq!(l.tip(), 1);
            assert_eq!(l.members(), &set(&[&a, &b]));
            assert!(l.is_revoked(&t.id()));
            assert!(!l.is_member(&f.id()));
        }
        // Learning the old admission later changes nothing.
        on_a.merge(&[sybil], &[]);
        assert!(!on_a.is_member(&f.id()));
        // And T cannot re-admit anyone, nor be re-admitted.
        let again = a.admit(&on_a, t.id());
        on_a.merge(&[again], &[]);
        assert!(!on_a.is_member(&t.id()));
    }

    #[test]
    fn records_from_non_members_and_floods_are_not_stored() {
        let (a, b) = (Dev::new(1), Dev::new(2));
        let mut l = ledger(&a, &[&a, &b]);
        let floods: Vec<RemovalRecord> = (10..60u8)
            .map(|i| {
                let stranger = Dev::new(i);
                stranger.record(&l, KIND_REMOVE, b.id(), vec![stranger.id(), a.id()], i)
            })
            .collect();
        let merged = l.merge(&[], &floods);
        assert!(merged.removals.is_empty());
        assert_eq!(l.removals().count(), 0);
        assert_eq!(l.tip(), 0);
        assert!(l.is_member(&b.id()));
    }

    #[test]
    fn a_strangers_flood_cannot_push_out_a_members_waiting_record() {
        let (a, b, c, d) = (Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4));
        let mut source = ledger(&a, &[&a, &b, &c, &d]);
        let first = a.remove(&source, c.id(), 5);
        source.merge(&[], std::slice::from_ref(&first));
        let second = a.remove(&source, d.id(), 6);
        let mut on_b = ledger(&b, &[&a, &b, &c, &d]);
        // The second step arrives first and has to wait for the first.
        on_b.merge(&[], &[second]);
        let flood: Vec<RemovalRecord> = (10..250u8)
            .map(|i| {
                let stranger = Dev::new(i);
                stranger.record(&on_b, KIND_REMOVE, b.id(), vec![stranger.id()], i)
            })
            .collect();
        on_b.merge(&[], &flood);
        on_b.merge(&[], &[first]);
        assert_eq!(on_b.tip(), 2);
        assert_eq!(on_b.members(), &set(&[&a, &b]));
    }

    #[test]
    fn a_counter_removal_by_the_target_never_wins() {
        // A removes T; T (whose id sorts lower) tries to remove B in the same epoch.
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3)]);
        let t = devs.remove(0);
        let (a, b) = (devs.remove(0), devs.remove(0));
        let mut on_b = ledger(&b, &[&a, &b, &t]);
        let by_a = a.remove(&on_b, t.id(), 7);
        let by_t = t.remove(&on_b, b.id(), 8);
        // T's record is ignored on B anyway (it targets B), so check a third device too.
        let c = Dev::new(4);
        let mut on_c = ledger(&c, &[&a, &b, &t, &c]);
        let by_a_c = a.remove(&on_c, t.id(), 7);
        let by_t_c = t.remove(&on_c, b.id(), 8);
        on_c.merge(&[], &[by_t_c, by_a_c.clone()]);
        assert_eq!(on_c.record_at(1).map(|r| r.signer), Some(a.id()));
        assert_eq!(on_c.new_secret_hash(1), Some(secret_hash(&[7; 32])));
        assert!(on_c.is_revoked(&t.id()) && on_c.is_member(&b.id()));
        assert!(on_c.conflicts().contains(&1));
        on_b.merge(&[], &[by_t, by_a]);
        assert_eq!(on_b.new_secret_hash(1), Some(secret_hash(&[7; 32])));
    }

    #[test]
    fn a_mutual_removal_adopts_neither_secret_and_the_lowest_survivor_recovers() {
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        // T sorts lowest, so a lowest-signer rule alone would hand it the secret.
        let t = devs.remove(0);
        let (a, b, c) = (devs.remove(0), devs.remove(0), devs.remove(0));
        let all = [&a, &b, &c, &t];
        let mut on_b = ledger(&b, &all);
        let mut on_a = ledger(&a, &all);
        let by_a = a.remove(&on_b, t.id(), 7);
        let by_t = t.remove(&on_b, a.id(), 8);
        on_b.merge(&[], &[by_t.clone(), by_a.clone()]);
        assert_eq!(on_b.tip(), 1);
        assert!(on_b.tip_is_contest());
        assert_eq!(on_b.new_secret_hash(1), None);
        assert!(on_b.is_revoked(&a.id()) && on_b.is_revoked(&t.id()));
        assert_eq!(on_b.members(), &set(&[&b, &c]));
        assert!(on_b.has_conflict_at(1));
        // B is the lowest survivor: it owes the recovery, and C does not.
        assert!(on_b.recovery_due());
        let mut on_c = ledger(&c, &all);
        on_c.merge(&[], &[by_a.clone(), by_t.clone()]);
        assert!(!on_c.recovery_due());
        let recover = b.record(
            &on_b,
            KIND_RECOVER,
            [0; 32],
            on_b.members().iter().copied().collect(),
            9,
        );
        on_b.merge(&[], std::slice::from_ref(&recover));
        on_c.merge(&[], std::slice::from_ref(&recover));
        for l in [&on_b, &on_c] {
            assert_eq!(l.tip(), 2);
            assert_eq!(l.new_secret_hash(2), Some(secret_hash(&[9; 32])));
            assert_eq!(
                l.record_at(2).map(|r| r.prev_hash),
                Some(secret_hash(&[1; 32]))
            );
            assert!(!l.recovery_due());
        }
        // A judges the epoch over the same records and sees that it is out: it stops before the
        // epoch instead of adopting its own record (it never falls back to a losing one).
        on_a.merge(&[], &[by_t, by_a, recover]);
        assert_eq!(on_a.tip(), 0);
        assert_eq!(on_a.new_secret_hash(1), None);
        // A recovery cannot follow an ordinary epoch.
        let mut plain = ledger(&b, &all);
        let bogus = b.record(
            &plain,
            KIND_RECOVER,
            [0; 32],
            set(&all).into_iter().collect(),
            5,
        );
        plain.merge(&[], &[bogus]);
        assert_eq!(plain.tip(), 0);
    }

    #[test]
    fn a_backdated_record_from_a_removed_device_is_rejected() {
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        let t = devs.remove(0);
        let (a, b, m) = (devs.remove(0), devs.remove(0), devs.remove(0));
        let mut on_b = ledger(&b, &[&a, &b, &m, &t]);
        // Epoch 1: A removes M. Epoch 2: A removes T.
        let first = a.remove(&on_b, m.id(), 5);
        on_b.merge(&[], std::slice::from_ref(&first));
        let snapshot = on_b.clone();
        let second = a.remove(&on_b, t.id(), 6);
        on_b.merge(&[], &[second]);
        assert_eq!(on_b.tip(), 2);
        // T now signs a competing epoch-1 record that removes A (T was a member at epoch 0, and
        // its id sorts lowest).
        let ancestor = ledger(&b, &[&a, &b, &m, &t]);
        let backdated = t.remove(&ancestor, a.id(), 9);
        let merged = on_b.merge(&[], std::slice::from_ref(&backdated));
        assert!(!merged.chain_changed);
        assert_eq!(on_b.tip(), 2);
        assert_eq!(on_b.record_at(1).map(|r| r.signer), Some(a.id()));
        assert!(on_b.is_member(&a.id()) && on_b.is_revoked(&t.id()));
        // A counter-removal in the epoch of T's own removal is a mutual removal, not a backdated
        // one: neither secret is adopted and both devices are out, as if it arrived first.
        let counter = t.remove(&snapshot, a.id(), 10);
        on_b.merge(&[], &[counter]);
        assert!(on_b.tip_is_contest());
        assert_eq!(on_b.tip(), 2);
        assert!(on_b.is_revoked(&a.id()) && on_b.is_revoked(&t.id()));
        assert_eq!(
            on_b.record_at(1).map(|r| r.id().ok()),
            Some(first.id().ok())
        );
    }

    #[test]
    fn a_losing_branch_that_moved_on_rebases_onto_the_winner() {
        let mut devs = sorted(vec![
            Dev::new(1),
            Dev::new(2),
            Dev::new(3),
            Dev::new(4),
            Dev::new(5),
        ]);
        let (a, b) = (devs.remove(0), devs.remove(0));
        let (t, u, v) = (devs.remove(0), devs.remove(0), devs.remove(0));
        let all = [&a, &b, &t, &u, &v];
        let mut on_b = ledger(&b, &all);
        let base = on_b.clone();
        // B removes U (epoch 1) and then V (epoch 2), not knowing A removed T at epoch 1.
        let b1 = b.remove(&on_b, u.id(), 21);
        on_b.merge(&[], &[b1]);
        let b2 = b.remove(&on_b, v.id(), 22);
        on_b.merge(&[], &[b2]);
        assert_eq!(on_b.tip(), 2);
        // A's record wins epoch 1 (A sorts lower): B re-bases even though it is at epoch 2.
        let a1 = a.remove(&base, t.id(), 11);
        let merged = on_b.merge(&[], &[a1]);
        assert!(merged.chain_changed);
        assert_eq!(on_b.tip(), 1);
        assert_eq!(on_b.new_secret_hash(1), Some(secret_hash(&[11; 32])));
        // U and V are members again until B re-issues its removals on the new tip.
        assert!(on_b.is_member(&u.id()) && on_b.is_member(&v.id()));
        assert!(!on_b.has_conflict_at(1));
        let again = b.remove(&on_b, u.id(), 23);
        on_b.merge(&[], &[again]);
        assert_eq!(on_b.tip(), 2);
        assert!(on_b.is_revoked(&u.id()));
    }

    #[test]
    fn the_result_does_not_depend_on_arrival_order() {
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        let (a, b, c, j) = (
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
        );
        let mut source = ledger(&c, &[&a, &b, &c]);
        let admit = b.admit(&source, j.id());
        source.merge(std::slice::from_ref(&admit), &[]);
        let r1 = a.remove(&source, b.id(), 3);
        source.merge(&[], std::slice::from_ref(&r1));
        let r2 = j.remove(&source, a.id(), 4);
        source.merge(&[], std::slice::from_ref(&r2));
        assert_eq!(source.tip(), 2);
        // The same records, delivered in reverse and one by one, give the same members.
        let mut target = ledger(&c, &[&a, &b, &c]);
        target.merge(&[], std::slice::from_ref(&r2));
        target.merge(&[], std::slice::from_ref(&r1));
        assert_eq!(
            target.tip(),
            0,
            "the removals wait for the admission they rely on"
        );
        target.merge(&[admit], &[]);
        assert_eq!(target.tip(), 2);
        assert_eq!(target.members(), source.members());
        assert_eq!(target.revoked(), source.revoked());
    }

    #[test]
    fn restoring_from_storage_gives_the_same_state_and_a_full_chain_fits_the_limits() {
        let (a, b) = (Dev::new(1), Dev::new(2));
        let mut l = ledger(&a, &[&a, &b]);
        let mut extras: Vec<Dev> = Vec::new();
        for i in 0..MAX_CHAIN_EPOCHS {
            let new = Dev::new(100 + i as u8);
            let admit = a.admit(&l, new.id());
            l.merge(&[admit], &[]);
            let removal = a.remove(&l, new.id(), i as u8);
            l.merge(&[], &[removal]);
            extras.push(new);
        }
        assert_eq!(l.tip(), MAX_CHAIN_EPOCHS as u64);
        assert_eq!(l.chain().len(), MAX_CHAIN_EPOCHS);
        let (admissions, removals) = l.export();
        assert_eq!(removals.len(), MAX_CHAIN_EPOCHS);
        let restored = Ledger::restore(
            a.id(),
            l.checkpoint().clone(),
            l.chain().to_vec(),
            admissions.clone(),
            removals.clone(),
        );
        assert_eq!(restored.tip(), l.tip());
        assert_eq!(restored.members(), l.members());
        assert_eq!(restored.revoked(), l.revoked());
        // A device that joined at the start catches up on all 64 steps at once.
        let mut fresh = ledger(&b, &[&a, &b]);
        fresh.merge(&admissions, &removals);
        assert_eq!(fresh.tip(), MAX_CHAIN_EPOCHS as u64);
        assert_eq!(fresh.members(), &set(&[&a, &b]));
        // One more step folds the oldest epoch into the checkpoint, keeping what was removed.
        let last = Dev::new(250);
        let admit = a.admit(&l, last.id());
        l.merge(&[admit], &[]);
        let removal = a.remove(&l, last.id(), 250);
        l.merge(&[], &[removal]);
        assert_eq!(l.chain().len(), MAX_CHAIN_EPOCHS);
        assert_eq!(l.checkpoint().epoch, 1);
        assert!(extras.iter().all(|d| l.is_revoked(&d.id())));
        let wire = l.checkpoint().to_wire();
        assert_eq!(Checkpoint::from_wire(&wire).as_ref(), Some(l.checkpoint()));
    }

    #[test]
    fn a_record_that_would_remove_this_device_is_never_adopted_here() {
        let (a, b, c) = (Dev::new(1), Dev::new(2), Dev::new(3));
        let mut on_b = ledger(&b, &[&a, &b, &c]);
        let targets_b = a.remove(&on_b, b.id(), 4);
        on_b.merge(&[], &[targets_b]);
        assert_eq!(on_b.tip(), 0);
        // Omitting B without naming it is the same as removing it, from B's point of view.
        let mut on_b = ledger(&b, &[&a, &b, &c]);
        let omits_b = a.record(&on_b, KIND_REMOVE, c.id(), vec![a.id()], 5);
        on_b.merge(&[], std::slice::from_ref(&omits_b));
        assert_eq!(on_b.tip(), 0);
        // But a record that left B out, followed by B's re-admission, is fine.
        let mut on_a = ledger(&a, &[&a, &b, &c]);
        on_a.merge(&[], std::slice::from_ref(&omits_b));
        let readmit = a.admit(&on_a, b.id());
        on_b.merge(&[readmit], &[]);
        assert_eq!(on_b.tip(), 1);
        assert!(on_b.is_member(&b.id()) && !on_b.is_member(&c.id()));
    }

    #[test]
    fn a_flood_on_one_parent_proves_equivocation_and_never_wins() {
        let (a, b, t) = (Dev::new(1), Dev::new(2), Dev::new(3));
        let mut on_b = ledger(&b, &[&a, &b, &t]);
        // T signs many competing records for the next epoch: two are kept, which is proof
        // enough that it equivocated; it is removed and its records remove no one.
        let flood: Vec<RemovalRecord> = (10..60).map(|i| t.remove(&on_b, a.id(), i)).collect();
        on_b.merge(&[], &flood);
        assert_eq!(on_b.removals().filter(|r| r.signer == t.id()).count(), 2);
        assert!(on_b.is_revoked(&t.id()));
        assert!(on_b.is_member(&a.id()) && on_b.is_member(&b.id()));
        // And admissions that change nothing (the same device again) are not stored.
        let mut on_a = ledger(&a, &[&a, &b, &t]);
        let new = Dev::new(70).id();
        let again: Vec<AdmissionRecord> = (0..20)
            .map(|i| {
                AdmissionRecord::sign(
                    &a.key,
                    new,
                    0,
                    on_a.tip_secret_hash(),
                    on_a.tip_chain_hash(),
                    i,
                )
                .unwrap_or_else(|_| unreachable!())
            })
            .collect();
        on_a.merge(&again, &[]);
        assert_eq!(on_a.admissions().count(), 1);
        assert!(on_a.is_member(&new));
    }

    #[test]
    fn equivocation_is_judged_the_same_whatever_the_arrival_order() {
        let (x, a, c, d1, d2) = (
            Dev::new(1),
            Dev::new(2),
            Dev::new(3),
            Dev::new(4),
            Dev::new(5),
        );
        let all = [&x, &a, &c, &d1, &d2];
        let base = ledger(&d1, &all);
        let x_a = x.remove(&base, a.id(), 6);
        let x_c = x.remove(&base, c.id(), 7);
        let a_x = a.remove(&base, x.id(), 8);
        for honest in [false, true] {
            let mut on_d1 = ledger(&d1, &all);
            let mut on_d2 = ledger(&d2, &all);
            on_d1.merge(&[], std::slice::from_ref(&x_a));
            on_d2.merge(&[], std::slice::from_ref(&x_c));
            if honest {
                on_d1.merge(&[], std::slice::from_ref(&a_x));
            }
            on_d1.merge(&[], std::slice::from_ref(&x_c));
            on_d2.merge(&[], std::slice::from_ref(&x_a));
            if honest {
                on_d2.merge(&[], std::slice::from_ref(&a_x));
            }
            for l in [&on_d1, &on_d2] {
                assert!(l.is_revoked(&x.id()), "honest={honest}");
                assert!(
                    l.is_member(&a.id()) && l.is_member(&c.id()),
                    "honest={honest}"
                );
                assert_eq!(l.tip(), 1);
            }
            assert_eq!(on_d1.chain(), on_d2.chain());
            // X signed two records for the epoch, so it is an equivocator whether or not A's
            // own removal of it arrived: the epoch is a contest that keeps A and C, removes X,
            // and carries every record as proof.
            assert!(on_d1.tip_is_contest(), "honest={honest}");
            assert_eq!(on_d1.record_at(1).map(|r| r.signer), None);
            let carried = on_d1.chain_records();
            assert!(
                carried.contains(&x_a) && carried.contains(&x_c),
                "honest={honest}"
            );
            if honest {
                assert!(carried.contains(&a_x));
            }
        }
    }

    #[test]
    fn a_contest_carries_every_candidate_so_a_late_equivocation_still_converges() {
        // A and B remove each other (a contest); C, the lowest survivor, recovers on it; then
        // X's two epoch-1 records arrive. X equivocated, so the epoch has to be judged again
        // over all four records: the proof must travel with the chain and remove X everywhere.
        let mut devs = sorted(vec![
            Dev::new(1),
            Dev::new(2),
            Dev::new(3),
            Dev::new(4),
            Dev::new(5),
        ]);
        let (c, a, b, d, x) = (
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
        );
        let all = [&a, &b, &c, &d, &x];
        let base = ledger(&d, &all);
        let a_b = a.remove(&base, b.id(), 5);
        let b_a = b.remove(&base, a.id(), 6);
        let x1 = x.remove(&base, c.id(), 7);
        let x2 = x.remove(&base, d.id(), 8);
        let mut on_c = ledger(&c, &all);
        on_c.merge(&[], &[a_b.clone(), b_a.clone()]);
        assert!(on_c.tip_is_contest());
        assert!(!on_c.is_revoked(&x.id()));
        let stale = c.record(
            &on_c,
            KIND_RECOVER,
            [0; 32],
            on_c.members().iter().copied().collect(),
            9,
        );
        on_c.merge(&[], std::slice::from_ref(&stale));
        assert_eq!(on_c.tip(), 2);
        on_c.merge(&[], &[x1.clone(), x2.clone()]);
        // Epoch 1 is judged again over every candidate: it carries all four records, removes
        // X as well as A and B, and drops the recovery signed on the old contest hash.
        assert_eq!(on_c.tip(), 1);
        assert!(on_c.tip_is_contest());
        assert!(on_c.is_revoked(&x.id()));
        assert_eq!(on_c.members(), &set(&[&c, &d]));
        let carried = on_c.chain_records();
        assert!(
            carried.contains(&a_b)
                && carried.contains(&b_a)
                && carried.contains(&x1)
                && carried.contains(&x2),
            "the contest must carry every record"
        );
        assert!(on_c.recovery_due());
        let recover = c.record(
            &on_c,
            KIND_RECOVER,
            [0; 32],
            on_c.members().iter().copied().collect(),
            10,
        );
        on_c.merge(&[], std::slice::from_ref(&recover));
        assert_eq!(on_c.tip(), 2);
        assert_eq!(on_c.new_secret_hash(2), Some(secret_hash(&[10; 32])));
        assert!(!on_c.recovery_due());
        // A device that got X's records first, and A's and B's later, ends with the same chain.
        let mut on_d = ledger(&d, &all);
        on_d.merge(&[], &[x1, x2]);
        on_d.merge(&[], &[b_a, a_b]);
        on_d.merge(&[], std::slice::from_ref(&recover));
        assert_eq!(on_d.chain(), on_c.chain());
        assert_eq!(on_d.members(), on_c.members());
        assert_eq!(on_d.revoked(), on_c.revoked());
    }

    #[test]
    fn an_equivocator_that_removes_nobody_never_flips_a_contest_back_to_a_record() {
        // A and T remove each other (a contest). T, already out of it, signs a second record
        // for the same epoch that removes B: it is an equivocator now, and its records remove
        // no one. The epoch must stay a contest instead of flipping back to A's record, which
        // would adopt a secret T still holds.
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        let (s, a, b, t) = (
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
        );
        let all = [&a, &b, &s, &t];
        let base = ledger(&s, &all);
        let a_t = a.remove(&base, t.id(), 5);
        let t_a = t.remove(&base, a.id(), 6);
        let mut on_s = ledger(&s, &all);
        on_s.merge(&[], &[a_t.clone(), t_a.clone()]);
        assert!(on_s.tip_is_contest());
        assert!(on_s.is_revoked(&a.id()) && on_s.is_revoked(&t.id()));
        let t_2 = t.remove(&base, b.id(), 7);
        on_s.merge(&[], std::slice::from_ref(&t_2));
        assert_eq!(on_s.tip(), 1);
        assert!(on_s.tip_is_contest());
        assert_eq!(on_s.new_secret_hash(1), None);
        assert!(on_s.record_at(1).is_none());
        assert!(on_s.is_revoked(&t.id()));
        let carried = on_s.chain_records();
        assert!(carried.contains(&a_t) && carried.contains(&t_2));
        // The lowest survivor recovers on that contest, and it is adopted: the epoch never
        // became a record.
        assert!(on_s.recovery_due());
        let recover = s.record(
            &on_s,
            KIND_RECOVER,
            [0; 32],
            on_s.members().iter().copied().collect(),
            8,
        );
        on_s.merge(&[], std::slice::from_ref(&recover));
        assert_eq!(on_s.tip(), 2);
        assert_eq!(on_s.new_secret_hash(2), Some(secret_hash(&[8; 32])));
        assert!(matches!(on_s.chain().first(), Some(Node::Contest(_))));
    }

    #[test]
    fn an_equivocator_omitted_or_readmitted_by_the_winner_is_still_removed() {
        let (a, b, c, d, x) = (
            Dev::new(1),
            Dev::new(2),
            Dev::new(3),
            Dev::new(4),
            Dev::new(5),
        );
        let all = [&a, &b, &c, &d, &x];
        let base = ledger(&c, &all);
        // A removes B and leaves X out of its surviving set, then X signs two records.
        let a_b = a.record(&base, KIND_REMOVE, b.id(), vec![a.id(), c.id()], 5);
        assert!(!a_b.keeps(&x.id()));
        let x1 = x.remove(&base, c.id(), 6);
        let x2 = x.remove(&base, d.id(), 7);
        let a_b_id = a_b.id().unwrap_or_else(|_| unreachable!());
        let readmit = AdmissionRecord::sign(&a.key, x.id(), 1, a_b.new_hash, a_b_id, 0)
            .unwrap_or_else(|_| unreachable!());
        // Omitting X from the survivors is not enough to keep it: the epoch is a contest.
        let mut on_c = ledger(&c, &all);
        on_c.merge(&[], &[a_b.clone(), x1.clone(), x2.clone()]);
        assert!(on_c.tip_is_contest());
        assert!(on_c.is_revoked(&x.id()));
        assert!(!on_c.is_member(&x.id()));
        assert_eq!(on_c.members(), &set(&[&a, &c, &d]));
        on_c.merge(std::slice::from_ref(&readmit), &[]);
        assert!(!on_c.is_member(&x.id()));
        // Even a re-admission stored while A's record stood alone (and did bring X back) can
        // never revive it once the epoch is re-judged.
        let mut on_d = ledger(&d, &all);
        on_d.merge(&[readmit], &[]);
        on_d.merge(&[], std::slice::from_ref(&a_b));
        assert!(
            on_d.is_member(&x.id()),
            "stored while A's record stood alone"
        );
        on_d.merge(&[], &[x1, x2]);
        assert!(on_d.tip_is_contest());
        assert!(on_d.is_revoked(&x.id()));
        assert!(!on_d.is_member(&x.id()));
    }

    #[test]
    fn a_revoked_devices_admission_never_takes_effect() {
        // X equivocates at epoch 1 and also admits Y in it: revocation is transitive over what
        // the device admitted, so Y never joins.
        let (a, b, c, x) = (Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4));
        let y = Dev::new(5);
        let all = [&a, &b, &c, &x];
        let base = ledger(&c, &all);
        // X admits Y into epoch 1 (the epoch in which X equivocates).
        let admit_y = AdmissionRecord::sign(
            &x.key,
            y.id(),
            1,
            base.tip_secret_hash(),
            base.tip_chain_hash(),
            0,
        )
        .unwrap_or_else(|_| unreachable!());
        let x1 = x.remove(&base, c.id(), 6);
        let x2 = x.remove(&base, a.id(), 7);
        let mut on_c = ledger(&c, &all);
        on_c.merge(&[admit_y], &[]);
        assert!(!on_c.is_member(&y.id()), "nothing to admit into yet");
        on_c.merge(&[], &[x1.clone(), x2.clone()]);
        assert!(on_c.is_revoked(&x.id()));
        assert!(!on_c.is_member(&y.id()));
        assert!(!on_c.is_revoked(&y.id()));
        // The same admission delivered once the contest is known changes nothing either.
        let mut on_b = ledger(&b, &all);
        on_b.merge(&[], &[x1, x2]);
        assert!(!on_b.is_member(&y.id()));
    }

    #[test]
    fn a_later_record_cannot_revive_a_device_an_earlier_epoch_removed() {
        // X is removed for equivocating; a recovery that names X among the survivors (its
        // signer had not heard of the proof) is never adopted, and X stays out.
        let (a, b, c, d, x) = (
            Dev::new(1),
            Dev::new(2),
            Dev::new(3),
            Dev::new(4),
            Dev::new(5),
        );
        let all = [&a, &b, &c, &d, &x];
        let base = ledger(&d, &all);
        let x1 = x.remove(&base, c.id(), 5);
        let x2 = x.remove(&base, a.id(), 6);
        let mut on_d = ledger(&d, &all);
        on_d.merge(&[], &[x1, x2]);
        assert!(on_d.tip_is_contest());
        assert!(on_d.is_revoked(&x.id()));
        let survivors: Vec<DeviceId> = on_d
            .members()
            .iter()
            .copied()
            .chain(std::iter::once(x.id()))
            .collect();
        let recover = d.record(&on_d, KIND_RECOVER, [0; 32], survivors, 7);
        on_d.merge(&[], std::slice::from_ref(&recover));
        assert_eq!(on_d.tip(), 1, "the record waits, it is not adopted");
        assert!(on_d.is_revoked(&x.id()) && !on_d.is_member(&x.id()));
    }

    #[test]
    fn every_device_judges_the_same_candidates_when_an_admission_was_missed() {
        // B admits C; A, offline, removes T without knowing C; T answers by removing A (keeping
        // C), or by removing B.
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        let (a, b, c, t) = (
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
        );
        let start = [&a, &b, &t];
        let unaware = ledger(&a, &start);
        let mut aware = ledger(&b, &start);
        let admit_c = b.admit(&aware, c.id());
        aware.merge(std::slice::from_ref(&admit_c), &[]);
        let r_a = a.remove(&unaware, t.id(), 5);
        for t_removes_a in [true, false] {
            let r_t = if t_removes_a {
                t.remove(&aware, a.id(), 6)
            } else {
                t.remove(&aware, b.id(), 6)
            };
            let mut on_b = ledger(&b, &start);
            let mut on_c = ledger(&c, &start);
            for l in [&mut on_b, &mut on_c] {
                l.merge(std::slice::from_ref(&admit_c), &[r_t.clone(), r_a.clone()]);
            }
            if t_removes_a {
                // A mutual removal: both devices agree on the contest and keep C.
                for l in [&on_b, &on_c] {
                    assert!(l.tip_is_contest());
                    assert_eq!(l.members(), &set(&[&b, &c]));
                }
            } else {
                // A's record wins everywhere. It leaves C out, so C stops before the epoch: it
                // never adopts T's losing record instead.
                assert_eq!(on_b.record_at(1).map(|r| r.signer), Some(a.id()));
                assert_eq!(on_c.tip(), 0);
                // Once B admits C again on top, C follows.
                let readmit = b.admit(&on_b, c.id());
                on_c.merge(&[readmit], &[]);
                assert_eq!(on_c.record_at(1).map(|r| r.signer), Some(a.id()));
                assert!(on_c.is_member(&c.id()));
            }
        }
    }

    #[test]
    fn a_removed_honest_survivor_stops_instead_of_splitting() {
        // C sorts below A. A removes B, C removes T, B removes C, all at once.
        let mut devs = sorted(vec![
            Dev::new(1),
            Dev::new(2),
            Dev::new(3),
            Dev::new(4),
            Dev::new(5),
        ]);
        let (c, a, b, d, t) = (
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
        );
        let all = [&a, &b, &c, &d, &t];
        let base = ledger(&d, &all);
        let r_a = a.remove(&base, b.id(), 1);
        let r_c = c.remove(&base, t.id(), 2);
        let r_b = b.remove(&base, c.id(), 3);
        let records = [r_b.clone(), r_c, r_a];
        for me in [&a, &c, &d, &t] {
            let mut l = ledger(me, &all);
            l.merge(&[], &records);
            assert_eq!(l.record_at(1).map(|r| r.signer), Some(a.id()));
        }
        // On B the same decision removes B: it stops, and never adopts its own record.
        let mut on_b = ledger(&b, &all);
        on_b.merge(&[], &records);
        assert_eq!(on_b.tip(), 0);
        assert_ne!(on_b.record_at(1).map(|r| r.id().ok()), Some(r_b.id().ok()));
    }

    #[test]
    fn a_removal_cycle_settles_on_one_contest_in_any_order() {
        let (a, b, c, d) = (Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4));
        let all = [&a, &b, &c, &d];
        let base = ledger(&d, &all);
        let records = [
            a.remove(&base, b.id(), 5),
            b.remove(&base, c.id(), 6),
            c.remove(&base, a.id(), 7),
        ];
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        let mut chains = Vec::new();
        for order in orders {
            let mut on_d = ledger(&d, &all);
            for i in order {
                on_d.merge(&[], std::slice::from_ref(&records[i]));
            }
            assert!(on_d.tip_is_contest());
            assert_eq!(on_d.members(), &set(&[&d]));
            chains.push(on_d.chain().to_vec());
        }
        assert!(chains.windows(2).all(|w| w[0] == w[1]));
    }

    #[test]
    fn a_late_counter_removal_rejudges_its_epoch_past_a_stale_tip() {
        // X removes A, then B on top, and reaches stale S first. A's removal of X for the same
        // epoch arrives later: the epoch is judged again (a mutual removal) and X's later epoch
        // goes with it.
        let (x, a, b, s) = (Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4));
        let all = [&x, &a, &b, &s];
        let base = ledger(&s, &all);
        let x_a = x.remove(&base, a.id(), 5);
        let mut x_view = ledger(&x, &all);
        x_view.merge(&[], std::slice::from_ref(&x_a));
        let x_b = x.remove(&x_view, b.id(), 6);
        let a_x = a.remove(&base, x.id(), 7);
        let mut on_s = ledger(&s, &all);
        on_s.merge(&[], &[x_a, x_b]);
        assert_eq!(on_s.tip(), 2);
        on_s.merge(&[], &[a_x]);
        assert_eq!(on_s.tip(), 1);
        assert!(on_s.tip_is_contest());
        assert!(on_s.is_revoked(&x.id()) && on_s.is_revoked(&a.id()));
        assert!(on_s.is_member(&b.id()));
        assert!(on_s.conflicts().contains(&1));
    }

    #[test]
    fn a_joiner_gets_its_admission_even_after_hundreds_of_others() {
        let (a, b) = (Dev::new(1), Dev::new(2));
        let mut l = ledger(&a, &[&a, &b]);
        let mut n: u16 = 0;
        for epoch in 0..60u8 {
            let mut dummies = Vec::new();
            for _ in 0..5 {
                dummies.push(Dev::numbered(n));
                n += 1;
            }
            let admits: Vec<AdmissionRecord> =
                dummies.iter().map(|d| a.admit(&l, d.id())).collect();
            l.merge(&admits, &[]);
            // Each epoch removes one and leaves the others out of the surviving set.
            let removal = a.record(
                &l,
                KIND_REMOVE,
                dummies[0].id(),
                vec![a.id(), b.id()],
                epoch,
            );
            l.merge(&[], &[removal]);
        }
        assert!(l.admissions().count() > MAX_ADMISSION_RECORDS);
        let j = Dev::numbered(9999);
        let admit_j = a.admit(&l, j.id());
        l.merge(&[admit_j], &[]);
        let needed = l.needed_admissions(Some(&j.id()));
        assert_eq!(needed.first().map(|r| r.device), Some(j.id()));
        let (admissions, removals) = l.export();
        assert!(admissions.iter().any(|r| r.device == j.id()));
        let mut on_b = ledger(&b, &[&a, &b]);
        on_b.merge(&admissions, &removals);
        assert_eq!(on_b.tip(), l.tip());
        assert!(on_b.is_member(&j.id()));
    }

    /// Merges nothing, then rebuilds from what would be stored: the state must not move.
    fn settled(l: &mut Ledger, me: &Dev) -> Ledger {
        for _ in 0..3 {
            l.merge(&[], &[]);
        }
        Ledger::restore(
            me.id(),
            l.checkpoint().clone(),
            l.chain().to_vec(),
            l.admissions().cloned().collect(),
            l.removals().cloned().collect(),
        )
    }

    #[test]
    fn a_removal_by_a_device_removed_later_stays_adopted() {
        // A removes B at epoch 1; C removes A at epoch 2.
        let (a, b, c, d) = (Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4));
        let all = [&a, &b, &c, &d];
        let mut on_d = ledger(&d, &all);
        let a_b = a.remove(&on_d, b.id(), 5);
        on_d.merge(&[], &[a_b]);
        let c_a = c.remove(&on_d, a.id(), 6);
        on_d.merge(&[], &[c_a]);
        assert_eq!(on_d.tip(), 2);
        let restored = settled(&mut on_d, &d);
        for l in [&on_d, &restored] {
            assert_eq!(l.tip(), 2);
            assert!(l.is_revoked(&a.id()) && l.is_revoked(&b.id()));
            assert_eq!(l.new_secret_hash(1), Some(secret_hash(&[5; 32])));
            assert_eq!(l.new_secret_hash(2), Some(secret_hash(&[6; 32])));
        }
    }

    #[test]
    fn a_recovery_by_a_device_removed_later_stays_adopted() {
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        let (r, c, a, t) = (
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
        );
        let all = [&r, &c, &a, &t];
        let mut on_c = ledger(&c, &all);
        let base = on_c.clone();
        let a_t = a.remove(&base, t.id(), 5);
        let t_a = t.remove(&base, a.id(), 6);
        on_c.merge(&[], &[a_t, t_a]);
        assert!(on_c.tip_is_contest());
        // R, the lowest survivor, recovers; then C removes R.
        let recover = r.record(
            &on_c,
            KIND_RECOVER,
            [0; 32],
            on_c.members().iter().copied().collect(),
            7,
        );
        on_c.merge(&[], &[recover]);
        let c_r = c.remove(&on_c, r.id(), 8);
        on_c.merge(&[], &[c_r]);
        assert_eq!(on_c.tip(), 3);
        let restored = settled(&mut on_c, &c);
        for l in [&on_c, &restored] {
            assert_eq!(l.tip(), 3);
            assert_eq!(l.new_secret_hash(2), Some(secret_hash(&[7; 32])));
            assert!(l.is_revoked(&r.id()) && l.is_revoked(&a.id()) && l.is_revoked(&t.id()));
        }
    }

    #[test]
    fn a_long_chain_with_contests_arrives_in_one_merge() {
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2)]);
        let (a, b) = (devs.remove(0), devs.remove(0));
        let mut l = ledger(&a, &[&a, &b]);
        let mut n: u16 = 0;
        let mut next = || {
            n += 1;
            Dev::numbered(n)
        };
        let mut contests = 0;
        while l.chain().len() < MAX_CHAIN_EPOCHS {
            let epoch = l.chain().len();
            if contests < 3 && epoch % 20 == 5 && l.chain().len() + 2 <= MAX_CHAIN_EPOCHS {
                // Two newcomers remove each other; A, the lowest member, recovers.
                let (x, y) = (next(), next());
                let admits = [a.admit(&l, x.id()), a.admit(&l, y.id())];
                l.merge(&admits, &[]);
                let (x_y, y_x) = (x.remove(&l, y.id(), 1), y.remove(&l, x.id(), 2));
                l.merge(&[], &[x_y, y_x]);
                assert!(l.tip_is_contest());
                let recover = a.record(
                    &l,
                    KIND_RECOVER,
                    [0; 32],
                    l.members().iter().copied().collect(),
                    3,
                );
                l.merge(&[], &[recover]);
                contests += 1;
            } else {
                let d = next();
                let admit = a.admit(&l, d.id());
                l.merge(&[admit], &[]);
                let removal = a.remove(&l, d.id(), 4);
                l.merge(&[], &[removal]);
            }
        }
        assert_eq!(contests, 3);
        assert_eq!(l.chain().len(), MAX_CHAIN_EPOCHS);
        let records = l.chain_records();
        assert!(records.len() >= MAX_CHAIN_EPOCHS + 3, "{}", records.len());
        // An epoch-0 member catches up in one merge, every chain record kept.
        let (admissions, removals) = l.export();
        let mut on_b = ledger(&b, &[&a, &b]);
        on_b.merge(&admissions, &removals);
        assert_eq!(on_b.tip(), l.tip());
        assert_eq!(on_b.chain(), l.chain());
        // So does a joiner, from the inviter's checkpoint and grant.
        let j = Dev::numbered(9000);
        let admit_j = a.admit(&l, j.id());
        l.merge(&[admit_j], &[]);
        let mut on_j = Ledger::new(j.id(), l.checkpoint().clone());
        on_j.merge(&l.needed_admissions(Some(&j.id())), &l.chain_records());
        assert_eq!(on_j.tip(), l.tip());
        assert!(on_j.is_member(&j.id()));
    }

    #[test]
    fn a_winner_that_keeps_an_equivocator_adopts_no_secret() {
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        let (a, c, b, x) = (
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
            devs.remove(0),
        );
        let all = [&a, &b, &c, &x];
        let base = ledger(&c, &all);
        // A removes B keeping X; X (which got A's secret) signs two records for the epoch.
        let a_b = a.remove(&base, b.id(), 5);
        assert!(a_b.keeps(&x.id()));
        let x1 = x.remove(&base, c.id(), 6);
        let x2 = x.remove(&base, a.id(), 7);
        let mut on_c = ledger(&c, &all);
        on_c.merge(&[], std::slice::from_ref(&a_b));
        assert_eq!(on_c.new_secret_hash(1), Some(a_b.new_hash));
        on_c.merge(&[], &[x1.clone(), x2.clone()]);
        assert!(on_c.tip_is_contest());
        assert_eq!(on_c.new_secret_hash(1), None, "A's secret is dropped");
        // B (A's target) and X (the equivocator) are out; A and C stay.
        assert!(on_c.is_revoked(&b.id()) && on_c.is_revoked(&x.id()));
        assert_eq!(on_c.members(), &set(&[&a, &c]));
        // The proof travels with the chain, and A (the lowest) owes the recovery.
        let carried = on_c.chain_records();
        assert!(carried.contains(&x1) && carried.contains(&x2) && carried.contains(&a_b));
        let on_a = {
            let mut l = ledger(&a, &all);
            l.merge(&[], &[a_b, x1, x2]);
            l
        };
        assert!(on_a.recovery_due());
        assert!(!on_c.recovery_due());
    }
}
