//! Filesystem-backed blind envelope store.
//!
//! Layout: `<root>/<mailbox_hex>/<envelope_hex>.<expires_at_secs>`. Encoding the expiry in the
//! file name lets the in-memory index be rebuilt from a directory scan after a restart, so the
//! server keeps no database and never sees anything but ciphertext.
//!
//! Concurrency: the index mutex is only held for bookkeeping. Writes reserve quota under the
//! lock, do disk I/O without it, then commit; deletes and sweeps unlink first and only forget
//! an entry once its file is gone, so a failed unlink never leaks untracked bytes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use scrip_proto::MailboxId;
use scrip_proto::envelope::is_well_formed_len;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::Mutex;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("mailbox quota exceeded")]
    MailboxFull,
    #[error("spool disk ceiling reached")]
    DiskFull,
    #[error("envelope not found")]
    NotFound,
    #[error("storage I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug)]
pub struct StoreLimits {
    pub max_mailbox_bytes: u64,
    pub max_mailbox_entries: usize,
    pub max_total_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct EnvelopeMeta {
    #[serde(serialize_with = "hex_id")]
    pub id: [u8; 32],
    pub size: u64,
    pub expires_at: u64,
}

fn hex_id<S: serde::Serializer>(id: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&hex::encode(id))
}

#[derive(Default)]
struct Mailbox {
    entries: HashMap<[u8; 32], EnvelopeMeta>,
    bytes: u64,
    reserved_bytes: u64,
    reserved_entries: usize,
}

impl Mailbox {
    fn is_unused(&self) -> bool {
        self.entries.is_empty() && self.reserved_entries == 0
    }
}

#[derive(Default)]
struct Index {
    mailboxes: HashMap<MailboxId, Mailbox>,
    /// Committed plus reserved bytes across all mailboxes.
    total_bytes: u64,
}

impl Index {
    fn insert(&mut self, mailbox: MailboxId, meta: EnvelopeMeta) {
        let mb = self.mailboxes.entry(mailbox).or_default();
        mb.bytes += meta.size;
        mb.entries.insert(meta.id, meta);
        self.total_bytes += meta.size;
    }

    /// Forgets an entry only if it still matches `expected` (it may have been replaced).
    fn remove_if(&mut self, mailbox: &MailboxId, expected: &EnvelopeMeta) -> bool {
        let Some(mb) = self.mailboxes.get_mut(mailbox) else {
            return false;
        };
        if mb.entries.get(&expected.id) != Some(expected) {
            return false;
        }
        mb.entries.remove(&expected.id);
        mb.bytes = mb.bytes.saturating_sub(expected.size);
        self.total_bytes = self.total_bytes.saturating_sub(expected.size);
        if mb.is_unused() {
            self.mailboxes.remove(mailbox);
        }
        true
    }

    fn release(&mut self, mailbox: &MailboxId, size: u64) {
        if let Some(mb) = self.mailboxes.get_mut(mailbox) {
            mb.reserved_bytes = mb.reserved_bytes.saturating_sub(size);
            mb.reserved_entries = mb.reserved_entries.saturating_sub(1);
            if mb.is_unused() {
                self.mailboxes.remove(mailbox);
            }
        }
        self.total_bytes = self.total_bytes.saturating_sub(size);
    }
}

pub struct Store {
    root: PathBuf,
    limits: StoreLimits,
    index: Mutex<Index>,
}

enum PutPlan {
    Done(EnvelopeMeta),
    Extend {
        from: PathBuf,
        meta: EnvelopeMeta,
        previous: EnvelopeMeta,
    },
    Write {
        stale: Option<EnvelopeMeta>,
    },
}

impl Store {
    /// Opens (creating if needed) the spool directory and rebuilds the index. Expired, torn
    /// (wrong-size), temporary, and unrecognised files are removed; a bad entry never stops
    /// the server from starting.
    pub async fn open(
        root: impl Into<PathBuf>,
        limits: StoreLimits,
        now: u64,
    ) -> Result<Self, StoreError> {
        let root = root.into();
        tokio::fs::create_dir_all(&root).await?;
        let mut index = Index::default();
        let mut dirs = tokio::fs::read_dir(&root).await?;
        while let Some(dir) = dirs.next_entry().await? {
            let Some(mailbox) = dir
                .file_name()
                .to_str()
                .and_then(|n| MailboxId::from_hex(n).ok())
            else {
                continue;
            };
            if !dir.file_type().await.is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if let Err(e) = scan_mailbox(&dir.path(), mailbox, now, &mut index).await {
                tracing::warn!(mailbox = %mailbox.to_hex(), error = %e, "skipping unreadable mailbox");
            }
            if !index.mailboxes.contains_key(&mailbox) {
                let _ = tokio::fs::remove_dir(dir.path()).await;
            }
        }
        Ok(Self {
            root,
            limits,
            index: Mutex::new(index),
        })
    }

    fn mailbox_dir(&self, mailbox: &MailboxId) -> PathBuf {
        self.root.join(mailbox.to_hex())
    }

    fn envelope_path(&self, mailbox: &MailboxId, meta: &EnvelopeMeta) -> PathBuf {
        self.mailbox_dir(mailbox)
            .join(format!("{}.{}", hex::encode(meta.id), meta.expires_at))
    }

    /// Whether the mailbox holds (or is about to hold) any envelope; unknown mailboxes must
    /// present proof of work.
    pub async fn mailbox_exists(&self, mailbox: &MailboxId) -> bool {
        self.index.lock().await.mailboxes.contains_key(mailbox)
    }

    /// Stores `body` under its BLAKE3 hash. Re-uploading live identical bytes is idempotent and
    /// extends the expiry if the new one is later; an expired duplicate is replaced.
    pub async fn put(
        &self,
        mailbox: MailboxId,
        body: &[u8],
        expires_at: u64,
        now: u64,
    ) -> Result<EnvelopeMeta, StoreError> {
        let id = *blake3::hash(body).as_bytes();
        let size = u64::try_from(body.len()).map_err(|_| StoreError::DiskFull)?;
        let meta = EnvelopeMeta {
            id,
            size,
            expires_at,
        };

        let plan = {
            let mut index = self.index.lock().await;
            let existing = index
                .mailboxes
                .get(&mailbox)
                .and_then(|mb| mb.entries.get(&id))
                .copied();
            match existing {
                Some(old) if old.expires_at > now && old.expires_at >= expires_at => {
                    PutPlan::Done(old)
                }
                Some(old) if old.expires_at > now => PutPlan::Extend {
                    from: self.envelope_path(&mailbox, &old),
                    meta,
                    previous: old,
                },
                stale => {
                    // An expired duplicate is being replaced, so it does not count against the
                    // checks. It is only dropped from the index once they pass; on rejection it
                    // stays tracked until the sweeper deletes it.
                    let stale_size = stale.map_or(0, |m| m.size);
                    if index.total_bytes - stale_size.min(index.total_bytes) + size
                        > self.limits.max_total_bytes
                    {
                        return Err(StoreError::DiskFull);
                    }
                    let fits = index.mailboxes.get(&mailbox).is_none_or(|mb| {
                        let entries = mb.entries.len() - usize::from(stale.is_some());
                        entries + mb.reserved_entries < self.limits.max_mailbox_entries
                            && mb.bytes - stale_size.min(mb.bytes) + mb.reserved_bytes + size
                                <= self.limits.max_mailbox_bytes
                    });
                    if !fits {
                        return Err(StoreError::MailboxFull);
                    }
                    if let Some(old) = stale {
                        index.remove_if(&mailbox, &old);
                    }
                    let mb = index.mailboxes.entry(mailbox).or_default();
                    mb.reserved_bytes += size;
                    mb.reserved_entries += 1;
                    index.total_bytes += size;
                    PutPlan::Write { stale }
                }
            }
        };

        match plan {
            PutPlan::Done(old) => Ok(old),
            PutPlan::Extend {
                from,
                meta,
                previous,
            } => {
                let to = self.envelope_path(&mailbox, &meta);
                tokio::fs::rename(&from, &to).await?;
                let mut index = self.index.lock().await;
                if index.remove_if(&mailbox, &previous) {
                    index.insert(mailbox, meta);
                }
                Ok(meta)
            }
            PutPlan::Write { stale } => {
                if let Some(old) = stale {
                    remove_file_if_present(&self.envelope_path(&mailbox, &old)).await?;
                }
                let written = self.write_durably(&mailbox, &meta, body).await;
                let mut index = self.index.lock().await;
                index.release(&mailbox, size);
                written?;
                let current = index
                    .mailboxes
                    .get(&mailbox)
                    .and_then(|mb| mb.entries.get(&id))
                    .copied();
                match current {
                    // A concurrent identical upload committed first.
                    Some(other) => {
                        if other != meta {
                            drop(index);
                            remove_file_if_present(&self.envelope_path(&mailbox, &meta)).await?;
                        }
                        Ok(other)
                    }
                    None => {
                        index.insert(mailbox, meta);
                        Ok(meta)
                    }
                }
            }
        }
    }

    async fn write_durably(
        &self,
        mailbox: &MailboxId,
        meta: &EnvelopeMeta,
        body: &[u8],
    ) -> Result<(), StoreError> {
        use tokio::io::AsyncWriteExt;

        let dir = self.mailbox_dir(mailbox);
        tokio::fs::create_dir_all(&dir).await?;
        let suffix: [u8; 8] =
            scrip_proto::keys::random_bytes().map_err(|_| std::io::Error::other("rng"))?;
        let tmp = dir.join(format!(
            "{}.{}.tmp",
            hex::encode(meta.id),
            hex::encode(suffix)
        ));
        let result = async {
            let mut file = tokio::fs::File::create(&tmp).await?;
            file.write_all(body).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&tmp, self.envelope_path(mailbox, meta)).await?;
            tokio::fs::File::open(&dir).await?.sync_all().await
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        Ok(result?)
    }

    pub async fn list(&self, mailbox: &MailboxId, now: u64) -> Vec<EnvelopeMeta> {
        let index = self.index.lock().await;
        let mut out: Vec<_> = index
            .mailboxes
            .get(mailbox)
            .map(|mb| {
                mb.entries
                    .values()
                    .filter(|m| m.expires_at > now)
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by_key(|m| (m.expires_at, m.id));
        out
    }

    pub async fn get(
        &self,
        mailbox: &MailboxId,
        id: &[u8; 32],
        now: u64,
    ) -> Result<Vec<u8>, StoreError> {
        let path = {
            let index = self.index.lock().await;
            let meta = index
                .mailboxes
                .get(mailbox)
                .and_then(|mb| mb.entries.get(id))
                .filter(|m| m.expires_at > now)
                .ok_or(StoreError::NotFound)?;
            self.envelope_path(mailbox, meta)
        };
        match tokio::fs::read(path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound),
            other => Ok(other?),
        }
    }

    pub async fn delete(&self, mailbox: &MailboxId, id: &[u8; 32]) -> Result<(), StoreError> {
        let meta = {
            let index = self.index.lock().await;
            index
                .mailboxes
                .get(mailbox)
                .and_then(|mb| mb.entries.get(id))
                .copied()
                .ok_or(StoreError::NotFound)?
        };
        remove_file_if_present(&self.envelope_path(mailbox, &meta)).await?;
        let emptied = {
            let mut index = self.index.lock().await;
            index.remove_if(mailbox, &meta);
            !index.mailboxes.contains_key(mailbox)
        };
        if emptied {
            // Fails harmlessly if a new upload has already recreated files there.
            let _ = tokio::fs::remove_dir(self.mailbox_dir(mailbox)).await;
        }
        Ok(())
    }

    /// Deletes every envelope whose TTL has passed and prunes emptied mailbox directories.
    /// Per-file failures are logged and retried on the next sweep. Returns how many were removed.
    pub async fn sweep_expired(&self, now: u64) -> usize {
        let expired: Vec<(MailboxId, EnvelopeMeta)> = {
            let index = self.index.lock().await;
            index
                .mailboxes
                .iter()
                .flat_map(|(mb, v)| {
                    v.entries
                        .values()
                        .filter(|m| m.expires_at <= now)
                        .map(|m| (*mb, *m))
                })
                .collect()
        };
        let mut removed = Vec::with_capacity(expired.len());
        for (mailbox, meta) in expired {
            match remove_file_if_present(&self.envelope_path(&mailbox, &meta)).await {
                Ok(()) => removed.push((mailbox, meta)),
                Err(e) => tracing::warn!(error = %e, "failed to remove expired envelope"),
            }
        }
        let mut emptied = Vec::new();
        {
            let mut index = self.index.lock().await;
            for (mailbox, meta) in &removed {
                if index.remove_if(mailbox, meta) && !index.mailboxes.contains_key(mailbox) {
                    emptied.push(*mailbox);
                }
            }
        }
        for mailbox in emptied {
            let _ = tokio::fs::remove_dir(self.mailbox_dir(&mailbox)).await;
        }
        removed.len()
    }

    pub async fn total_bytes(&self) -> u64 {
        self.index.lock().await.total_bytes
    }
}

async fn scan_mailbox(
    dir: &Path,
    mailbox: MailboxId,
    now: u64,
    index: &mut Index,
) -> std::io::Result<()> {
    let mut files = tokio::fs::read_dir(dir).await?;
    while let Some(file) = files.next_entry().await? {
        let parsed = file.file_name().to_str().and_then(parse_file_name);
        let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
        let keep = parsed
            .filter(|(_, expires_at)| *expires_at > now)
            .filter(|_| usize::try_from(size).is_ok_and(is_well_formed_len));
        match keep {
            Some((id, expires_at)) => index.insert(
                mailbox,
                EnvelopeMeta {
                    id,
                    size,
                    expires_at,
                },
            ),
            None => {
                if let Err(e) = tokio::fs::remove_file(file.path()).await {
                    tracing::warn!(path = %file.path().display(), error = %e, "failed to remove stale spool file");
                }
            }
        }
    }
    Ok(())
}

async fn remove_file_if_present(path: &Path) -> Result<(), StoreError> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn parse_file_name(name: &str) -> Option<([u8; 32], u64)> {
    let (id_hex, expires) = name.split_once('.')?;
    let mut id = [0u8; 32];
    hex::decode_to_slice(id_hex, &mut id).ok()?;
    Some((id, expires.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use scrip_proto::envelope::sealed_len;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const MB_A: MailboxId = MailboxId([1; 32]);
    const MB_B: MailboxId = MailboxId([2; 32]);

    /// Smallest well-formed envelope size, so files survive the restart shape check.
    fn env(fill: u8) -> Vec<u8> {
        vec![fill; sealed_len(0)]
    }

    fn limits(envelopes_per_mailbox: u64, total_envelopes: u64, max_entries: usize) -> StoreLimits {
        let one = u64::try_from(sealed_len(0)).unwrap_or(u64::MAX);
        StoreLimits {
            max_mailbox_bytes: envelopes_per_mailbox * one,
            max_mailbox_entries: max_entries,
            max_total_bytes: total_envelopes * one,
        }
    }

    #[test]
    fn parses_only_well_formed_names() {
        let id = [0xAB; 32];
        assert_eq!(
            parse_file_name(&format!("{}.42", hex::encode(id))),
            Some((id, 42))
        );
        assert_eq!(
            parse_file_name(&format!("{}.abcd.tmp", hex::encode(id))),
            None
        );
        assert_eq!(parse_file_name("abc.42"), None);
        assert_eq!(parse_file_name("noext"), None);
    }

    #[tokio::test]
    async fn put_is_idempotent_and_enforces_byte_entry_and_disk_quotas() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(2, 3, 10), 0).await?;
        let a = store.put(MB_A, &env(1), 100, 0).await?;
        assert_eq!(store.put(MB_A, &env(1), 100, 0).await?, a);
        store.put(MB_A, &env(2), 100, 0).await?;
        assert!(matches!(
            store.put(MB_A, &env(3), 100, 0).await,
            Err(StoreError::MailboxFull)
        ));
        store.put(MB_B, &env(4), 100, 0).await?;
        assert!(matches!(
            store.put(MB_B, &env(5), 100, 0).await,
            Err(StoreError::DiskFull)
        ));
        // Failed reservations are fully released.
        assert_eq!(store.total_bytes().await, 3 * u64::try_from(sealed_len(0))?);

        let capped = Store::open(dir.path().join("c"), limits(100, 100, 1), 0).await?;
        capped.put(MB_A, &env(1), 100, 0).await?;
        assert!(matches!(
            capped.put(MB_A, &env(2), 100, 0).await,
            Err(StoreError::MailboxFull)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn retry_after_expiry_restores_envelope_and_retry_extends_ttl() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        store.put(MB_A, &env(1), 100, 0).await?;
        // Retried after expiry but before any sweep: must be visible again with the new TTL.
        let again = store.put(MB_A, &env(1), 300, 200).await?;
        assert_eq!(again.expires_at, 300);
        assert_eq!(store.list(&MB_A, 200).await, [again]);
        // Live retry with a later expiry extends it; an earlier one does not shorten it.
        assert_eq!(store.put(MB_A, &env(1), 500, 250).await?.expires_at, 500);
        assert_eq!(store.put(MB_A, &env(1), 400, 250).await?.expires_at, 500);
        assert_eq!(store.get(&MB_A, &again.id, 450).await?, env(1));
        assert_eq!(store.total_bytes().await, u64::try_from(sealed_len(0))?);
        Ok(())
    }

    #[tokio::test]
    async fn rejected_replacement_keeps_expired_duplicate_tracked() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 2, 10), 0).await?;
        store.put(MB_A, &env(1), 100, 0).await?;
        store.put(MB_B, &env(2), 1000, 0).await?;
        // Disk is full; a different body for MB_A at t=200 is refused even though MB_A's
        // first envelope has expired, and that expired file stays accounted for.
        assert!(matches!(
            store.put(MB_A, &env(3), 900, 200).await,
            Err(StoreError::DiskFull)
        ));
        assert_eq!(store.total_bytes().await, 2 * u64::try_from(sealed_len(0))?);
        // Retrying the expired body itself replaces it in place within quota.
        assert_eq!(store.put(MB_A, &env(1), 900, 200).await?.expires_at, 900);
        assert_eq!(store.total_bytes().await, 2 * u64::try_from(sealed_len(0))?);
        assert_eq!(store.sweep_expired(200).await, 0);
        Ok(())
    }

    #[tokio::test]
    async fn delete_frees_quota_and_prunes_directory() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(1, 10, 10), 0).await?;
        let meta = store.put(MB_A, &env(1), 100, 0).await?;
        store.delete(&MB_A, &meta.id).await?;
        assert!(!store.mailbox_exists(&MB_A).await);
        assert!(!dir.path().join(MB_A.to_hex()).exists());
        assert!(matches!(
            store.delete(&MB_A, &meta.id).await,
            Err(StoreError::NotFound)
        ));
        store.put(MB_A, &env(2), 100, 0).await?;
        Ok(())
    }

    #[tokio::test]
    async fn expired_envelopes_are_hidden_then_swept_with_their_directory() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
        let short = store.put(MB_A, &env(1), 10, 0).await?;
        store.put(MB_B, &env(2), 10, 0).await?;
        store.put(MB_A, &env(3), 1000, 0).await?;
        assert_eq!(store.list(&MB_A, 10).await.len(), 1);
        assert!(matches!(
            store.get(&MB_A, &short.id, 10).await,
            Err(StoreError::NotFound)
        ));
        assert_eq!(store.sweep_expired(10).await, 2);
        assert_eq!(store.total_bytes().await, u64::try_from(sealed_len(0))?);
        assert!(!dir.path().join(MB_B.to_hex()).exists());
        assert!(!store.mailbox_exists(&MB_B).await);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_identical_puts_store_once() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = std::sync::Arc::new(Store::open(dir.path(), limits(10, 10, 10), 0).await?);
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                tokio::spawn(async move { store.put(MB_A, &env(7), 100, 0).await })
            })
            .collect();
        for t in tasks {
            t.await??;
        }
        assert_eq!(store.list(&MB_A, 0).await.len(), 1);
        assert_eq!(store.total_bytes().await, u64::try_from(sealed_len(0))?);
        let files = std::fs::read_dir(dir.path().join(MB_A.to_hex()))?.count();
        assert_eq!(files, 1);
        Ok(())
    }

    #[tokio::test]
    async fn reopen_rebuilds_index_and_drops_expired_torn_and_temp_files() -> TestResult {
        let dir = tempfile::tempdir()?;
        {
            let store = Store::open(dir.path(), limits(10, 10, 10), 0).await?;
            store.put(MB_A, &env(1), 1000, 0).await?;
            store.put(MB_A, &env(2), 50, 0).await?;
        }
        let mb_dir = dir.path().join(MB_A.to_hex());
        let stray = mb_dir.join("deadbeef.0011.tmp");
        tokio::fs::write(&stray, b"partial").await?;
        let torn = mb_dir.join(format!("{}.9999", hex::encode([9u8; 32])));
        tokio::fs::write(&torn, b"short").await?;
        // A hex-named regular file at the root must not abort startup.
        tokio::fs::write(dir.path().join(MB_B.to_hex()), b"oops").await?;

        let store = Store::open(dir.path(), limits(10, 10, 10), 100).await?;
        let listed = store.list(&MB_A, 100).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(store.get(&MB_A, &listed[0].id, 100).await?, env(1));
        assert!(!stray.exists());
        assert!(!torn.exists());
        Ok(())
    }
}
