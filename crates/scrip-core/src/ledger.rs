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
//! every device it keeps was a member at `e - 1`, and it would keep this device a member (a
//! device ignores records that remove it). Among candidates, a record whose signer is the target
//! of another candidate is *contested*. If some candidates are clean, the clean record with the
//! lowest signer id (then target, then record id) wins and the others are kept for audit. If
//! every candidate is contested (two members removing each other), the epoch adopts **no**
//! secret: every contested signer is removed, the chain hash becomes [`contest_hash`] of the
//! records, and the lowest remaining member rotates the survivors to a fresh secret with a
//! recovery record ([`Ledger::recovery_due`]). A device never adopts a secret chosen by a member
//! that was being removed in the same epoch.
//!
//! The adopted chain is persisted. A record for an epoch this device already adopted is only
//! considered (or even stored) if its signer is still a member now, or (only while that epoch is
//! the tip) it removes the signer of the record this device adopted there (a counter-removal),
//! and never if its signer was removed at a later epoch: a removed device cannot backdate a record to rewrite history before its own
//! removal, nor fill storage with records for epochs it was once a member in. Once an epoch is
//! contested, only current members can add to it. When a considered record
//! wins an earlier epoch, the device re-bases: it drops its chain (and secrets) from that epoch
//! and continues from the winner.
//!
//! Everything here is pure and deterministic: the same checkpoint, adopted chain and records
//! give the same members, regardless of the order records arrived in or what the replicated
//! `devices` map says.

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
    /// Derived: epochs where a candidate was contested.
    conflicts: BTreeSet<u64>,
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
            conflicts: BTreeSet::new(),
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

    /// What to hand a peer: the adopted chain's records first, then other stored removals; the
    /// admissions that the checkpoint or a surviving set refers to first, then the rest. Bounded
    /// by the frame limits, so padding can never push a real revocation out.
    pub fn export(&self) -> (Vec<AdmissionRecord>, Vec<RemovalRecord>) {
        let mut removals = self.chain_records();
        let on_chain: BTreeSet<RecordId> = removals.iter().filter_map(|r| r.id().ok()).collect();
        let mut rest: Vec<&RemovalRecord> = self
            .removals
            .iter()
            .filter(|(id, _)| !on_chain.contains(*id))
            .map(|(_, r)| r)
            .collect();
        // Newest first: older losers matter least.
        rest.sort_by_key(|r| std::cmp::Reverse(r.epoch));
        removals.extend(rest.into_iter().cloned());
        removals.truncate(MAX_REMOVAL_RECORDS);

        let mut referenced: BTreeSet<DeviceId> = self.members().clone();
        for step in &self.steps {
            referenced.extend(step.active.iter().copied());
        }
        let (mut admissions, others): (Vec<AdmissionRecord>, Vec<AdmissionRecord>) = self
            .admissions
            .values()
            .cloned()
            .partition(|a| referenced.contains(&a.device));
        admissions.sort_by_key(|a| a.epoch);
        admissions.extend(others);
        admissions.truncate(MAX_ADMISSION_RECORDS);
        (admissions, removals)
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

    /// Devices whose records are worth waiting for: members at some adopted epoch, and devices
    /// admitted by one (followed through waiting admissions too).
    /// A removed device is never known: its records go to the strangers' pool, and only a
    /// same-epoch counter-removal of its own is still judged (see [`Ledger::may_compete`]).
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
        loop {
            let before = known.len();
            for record in self.pending_admissions.values() {
                if known.contains(&record.admitted_by) && !self.revoked.contains(&record.device) {
                    known.insert(record.device);
                }
            }
            if known.len() == before {
                return known;
            }
        }
    }

    /// Moves records whose signer became known from the strangers' pool into the waiting queue,
    /// and keeps the strangers' pool small. A stranger's flood can only push out other
    /// strangers, never a known member's waiting record.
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
        let ready: Vec<RecordId> = self
            .strange_removals
            .iter()
            .filter(|(_, r)| {
                known.contains(&r.signer)
                    || (self.revoked.contains(&r.signer) && self.may_compete(r))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in ready {
            if let Some(record) = self.strange_removals.remove(&id) {
                if self.pending_removals.len() >= MAX_PENDING {
                    self.pending_removals.pop_first();
                }
                self.pending_removals.insert(id, record);
            }
        }
        while self.strange_admissions.len() > MAX_STRANGERS {
            self.strange_admissions.pop_first();
        }
        while self.strange_removals.len() > MAX_STRANGERS {
            self.strange_removals.pop_first();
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
            || self.admissions.values().any(|a| {
                a.device == record.device
                    && a.epoch == record.epoch
                    && a.prev_chain_hash == record.prev_chain_hash
            })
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
        // A removed device's records are worthless, except a counter-removal for the epoch it
        // was removed in while that epoch is still the tip (judged as a mutual removal).
        if self.revoked.contains(&record.signer)
            && !(record.epoch <= self.tip() && self.may_compete(record))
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
        // One record per signer on each parent: an honest device signs at most one there (a
        // removal that lost is signed again on the winner), so a flood from one member cannot
        // fill storage and crowd out the record that removes it.
        if self.removals.values().any(|r| {
            r.signer == record.signer
                && r.epoch == record.epoch
                && r.prev_chain_hash == record.prev_chain_hash
        }) {
            return Fate::Drop;
        }
        if record.epoch > self.tip() {
            // The next epoch: only a record that can actually be adopted on the tip.
            return if self.is_candidate(record, self.tip_step(), self.tip_is_contest()) {
                Fate::Store
            } else {
                Fate::Wait
            };
        }
        // A record for an epoch this device already adopted: it must extend the same parent,
        // never come from a device its chain removed later (a backdated record), and otherwise
        // count only while it may compete there.
        if before.chain_hash != record.prev_chain_hash {
            return if self.is_member(&record.signer) {
                Fate::Wait
            } else {
                Fate::Drop
            };
        }
        if self.removed_after(record.epoch).contains(&record.signer) {
            Fate::Drop
        } else if self.may_compete(record) {
            Fate::Store
        } else if self.is_member(&record.signer) {
            Fate::Wait
        } else {
            Fate::Drop
        }
    }

    /// Devices the adopted chain removed at epochs after `epoch`.
    fn removed_after(&self, epoch: u64) -> BTreeSet<DeviceId> {
        self.steps
            .iter()
            .filter(|s| s.epoch > epoch)
            .flat_map(|s| s.revoked_here.iter().copied())
            .collect()
    }

    /// Whether a record not adopted for its (already adopted) epoch may compete with the node
    /// there: its signer is still a member now, or, while that epoch is still the tip, the
    /// record removes the signer of the record adopted there (a counter-removal, judged as a
    /// mutual removal). Once the mesh has moved past the epoch, a counter-removal from the
    /// removed device is backdated and ignored, so it can never roll back later epochs. Once an
    /// epoch is contested, only current members can add to it, so a removed device cannot keep
    /// changing the contest.
    fn may_compete(&self, record: &RemovalRecord) -> bool {
        let Some(node) = self.node(record.epoch) else {
            return true;
        };
        if self.removed_after(record.epoch).contains(&record.signer) {
            return false;
        }
        if self.is_member(&record.signer) {
            return true;
        }
        match node {
            Node::Record(id) => {
                record.epoch == self.tip()
                    && record.is_remove()
                    && self
                        .removals
                        .get(id)
                        .is_some_and(|r| r.signer == record.target)
            }
            Node::Contest(_) => false,
        }
    }

    /// Recomputes every derived value from the checkpoint and the adopted chain, dropping the
    /// chain from the first node whose records are missing.
    fn derive(&mut self) {
        let mut index = self.admission_index();
        let mut revoked = self.checkpoint.revoked.clone();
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
            let derived = match node {
                Node::Record(id) => self.removals.get(id).map(|record| {
                    let revoked_here: BTreeSet<DeviceId> = if record.is_remove() {
                        BTreeSet::from([record.target])
                    } else {
                        BTreeSet::new()
                    };
                    (
                        record.surviving.iter().copied().collect::<BTreeSet<_>>(),
                        *id,
                        record.new_hash,
                        revoked_here,
                    )
                }),
                Node::Contest(ids) => {
                    let signers: Option<BTreeSet<DeviceId>> = ids
                        .iter()
                        .map(|id| self.removals.get(id).map(|r| r.signer))
                        .collect();
                    signers.map(|signers| {
                        let base: BTreeSet<DeviceId> =
                            prev.active.difference(&signers).copied().collect();
                        (base, contest_hash(ids), prev.secret_hash, signers)
                    })
                }
            };
            let Some((base, chain_hash, secret_hash, revoked_here)) = derived else {
                break;
            };
            revoked.extend(revoked_here.iter().copied());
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
    }

    fn admission_index(&self) -> BTreeMap<u64, Vec<&AdmissionRecord>> {
        let mut index: BTreeMap<u64, Vec<&AdmissionRecord>> = BTreeMap::new();
        for record in self.admissions.values() {
            if !record.is_genesis() {
                index.entry(record.epoch).or_default().push(record);
            }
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
    fn is_candidate(&self, record: &RemovalRecord, prev: &Step, prev_is_contest: bool) -> bool {
        let structural = record.epoch == prev.epoch + 1
            && record.prev_chain_hash == prev.chain_hash
            && record.prev_hash == prev.secret_hash
            && prev.active.contains(&record.signer)
            && record.surviving.iter().all(|id| prev.active.contains(id))
            && if record.kind == KIND_RECOVER {
                prev_is_contest
            } else {
                prev.active.contains(&record.target)
            };
        if !structural {
            return false;
        }
        // A device never adopts a record that would take it out of the mesh.
        if prev.active.contains(&self.self_id) {
            if record.is_remove() && record.target == self.self_id {
                return false;
            }
            if !record.keeps(&self.self_id) && !self.readmitted_after(record) {
                return false;
            }
        }
        true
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

    /// Adopts the best chain from the stored records: re-checks every adopted epoch against
    /// competing records (re-basing when one wins), then extends the tip as far as records
    /// allow. Folds epochs older than [`MAX_CHAIN_EPOCHS`] into the checkpoint.
    fn advance(&mut self) {
        let mut by_epoch: BTreeMap<u64, Vec<(RecordId, RemovalRecord)>> = BTreeMap::new();
        for (id, record) in &self.removals {
            by_epoch
                .entry(record.epoch)
                .or_default()
                .push((*id, record.clone()));
        }
        let mut conflicts = BTreeSet::new();
        let mut k = 0usize;
        while let Some(prev) = self.steps.get(k).cloned() {
            let epoch = prev.epoch + 1;
            if epoch >= MAX_REMOVAL_EPOCH {
                break;
            }
            let prev_is_contest = k > 0 && matches!(self.chain.get(k - 1), Some(Node::Contest(_)));
            let candidates: Vec<&(RecordId, RemovalRecord)> = by_epoch
                .get(&epoch)
                .map(|list| {
                    list.iter()
                        .filter(|(_, r)| self.is_candidate(r, &prev, prev_is_contest))
                        .collect()
                })
                .unwrap_or_default();
            let current = self.chain.get(k).cloned();
            let admissible: Vec<&(RecordId, RemovalRecord)> = match &current {
                None => candidates,
                Some(node) => {
                    let adopted: BTreeSet<RecordId> = match node {
                        Node::Record(id) => BTreeSet::from([*id]),
                        Node::Contest(ids) => ids.iter().copied().collect(),
                    };
                    candidates
                        .into_iter()
                        .filter(|(id, r)| adopted.contains(id) || self.may_compete(r))
                        .collect()
                }
            };
            if admissible.is_empty() {
                // Nothing (any longer) extends this epoch.
                if self.chain.len() > k {
                    self.chain.truncate(k);
                    self.derive();
                }
                break;
            }
            let (decision, contested) = decide(&admissible);
            if contested {
                conflicts.insert(epoch);
            }
            if current.as_ref() != Some(&decision) {
                self.chain.truncate(k);
                self.chain.push(decision);
                self.derive();
                if self.chain.len() <= k {
                    break;
                }
            }
            k += 1;
        }
        self.conflicts = conflicts;
        self.fold();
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

/// The decision for one epoch among admissible candidates, and whether any was contested.
fn decide(candidates: &[&(RecordId, RemovalRecord)]) -> (Node, bool) {
    let targets: BTreeSet<DeviceId> = candidates
        .iter()
        .filter(|(_, r)| r.is_remove())
        .map(|(_, r)| r.target)
        .collect();
    let clean: Vec<&&(RecordId, RemovalRecord)> = candidates
        .iter()
        .filter(|(_, r)| !targets.contains(&r.signer))
        .collect();
    let contested = clean.len() < candidates.len();
    match clean
        .into_iter()
        .min_by(|(aid, a), (bid, b)| (a.signer, a.target, aid).cmp(&(b.signer, b.target, bid)))
    {
        Some((id, _)) => (Node::Record(*id), contested),
        None => {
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
        // A ignores the record that removes it, keeps its own secret, and refuses the recovery.
        on_a.merge(&[], &[by_t, by_a, recover]);
        assert_eq!(on_a.tip(), 1);
        assert_eq!(on_a.new_secret_hash(1), Some(secret_hash(&[7; 32])));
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
    fn a_removed_device_cannot_pad_storage_or_churn_a_contest() {
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        let t = devs.remove(0);
        let (a, c) = (devs.remove(0), devs.remove(0));
        let all = [&a, &c, &t];
        let mut on_c = ledger(&c, &all);
        let base = on_c.clone();
        let by_a = a.remove(&base, t.id(), 7);
        let by_t = t.remove(&base, a.id(), 8);
        on_c.merge(&[], &[by_a, by_t]);
        assert!(on_c.tip_is_contest());
        let chain = on_c.chain().to_vec();
        let stored = on_c.removals().count();
        // T keeps sending fresh counter-removals for the contested epoch: none is stored and
        // the contest (and its chain hash) stays as it was.
        let more: Vec<RemovalRecord> = (20..40).map(|i| t.remove(&base, a.id(), i)).collect();
        let merged = on_c.merge(&[], &more);
        assert!(merged.removals.is_empty());
        assert_eq!(on_c.chain(), chain.as_slice());
        assert_eq!(on_c.removals().count(), stored);
        // Nor can it fill storage with admissions into the epoch it was still a member in.
        let sybils: Vec<AdmissionRecord> =
            (50..60).map(|i| t.admit(&base, Dev::new(i).id())).collect();
        assert!(on_c.merge(&sybils, &[]).admissions.is_empty());
        assert_eq!(on_c.admissions().count(), 0);
    }

    #[test]
    fn a_counter_removal_after_the_mesh_moved_on_rolls_nothing_back() {
        let mut devs = sorted(vec![Dev::new(1), Dev::new(2), Dev::new(3), Dev::new(4)]);
        let t = devs.remove(0);
        let (a, b, m) = (devs.remove(0), devs.remove(0), devs.remove(0));
        let mut on_b = ledger(&b, &[&a, &b, &m, &t]);
        let base = on_b.clone();
        let by_a = a.remove(&on_b, t.id(), 5);
        on_b.merge(&[], &[by_a]);
        let next = a.remove(&on_b, m.id(), 6);
        on_b.merge(&[], std::slice::from_ref(&next));
        assert_eq!(on_b.tip(), 2);
        // T's counter-removal of A for epoch 1 arrives only now: it is backdated.
        let counter = t.remove(&base, a.id(), 9);
        let merged = on_b.merge(&[], &[counter]);
        assert!(merged.removals.is_empty() && !merged.chain_changed);
        assert_eq!(on_b.tip(), 2);
        assert!(on_b.is_member(&a.id()) && !on_b.tip_is_contest());
        assert!(on_b.conflicts().is_empty());
    }

    #[test]
    fn a_member_cannot_fill_storage_with_records_or_admissions() {
        let (a, b, t) = (Dev::new(1), Dev::new(2), Dev::new(3));
        let mut on_b = ledger(&b, &[&a, &b, &t]);
        // T signs many competing records for the next epoch: one is kept.
        let flood: Vec<RemovalRecord> = (10..60).map(|i| t.remove(&on_b, a.id(), i)).collect();
        on_b.merge(&[], &flood);
        assert_eq!(on_b.removals().filter(|r| r.signer == t.id()).count(), 1);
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
    fn a_record_that_would_remove_this_device_is_ignored_here() {
        let (a, b, c) = (Dev::new(1), Dev::new(2), Dev::new(3));
        let mut on_b = ledger(&b, &[&a, &b, &c]);
        let targets_b = a.remove(&on_b, b.id(), 4);
        // Omitting B without naming it is the same as removing it, from B's point of view.
        let omits_b = a.record(&on_b, KIND_REMOVE, c.id(), vec![a.id()], 5);
        on_b.merge(&[], &[targets_b, omits_b.clone()]);
        assert_eq!(on_b.tip(), 0);
        // But a record that left B out, followed by B's re-admission, is fine.
        let mut on_a = ledger(&a, &[&a, &b, &c]);
        on_a.merge(&[], std::slice::from_ref(&omits_b));
        let readmit = a.admit(&on_a, b.id());
        on_b.merge(&[readmit], &[]);
        assert_eq!(on_b.tip(), 1);
        assert!(on_b.is_member(&b.id()) && !on_b.is_member(&c.id()));
    }
}
