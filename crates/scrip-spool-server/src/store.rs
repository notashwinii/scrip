//! Filesystem-backed blind envelope store.
//!
//! Layout: `<root>/<mailbox_hex>/<envelope_hex>.<expires_at_secs>`. Encoding the expiry in the
//! file name lets the in-memory index be rebuilt from a directory scan after a restart, so the
//! server keeps no database and never sees anything but ciphertext.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use scrip_proto::MailboxId;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::Mutex;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("mailbox quota of {0} bytes exceeded")]
    MailboxFull(u64),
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
struct Index {
    mailboxes: HashMap<MailboxId, Vec<EnvelopeMeta>>,
    total_bytes: u64,
}

impl Index {
    fn insert(&mut self, mailbox: MailboxId, meta: EnvelopeMeta) {
        self.total_bytes += meta.size;
        self.mailboxes.entry(mailbox).or_default().push(meta);
    }

    fn mailbox_bytes(&self, mailbox: &MailboxId) -> u64 {
        self.mailboxes
            .get(mailbox)
            .map_or(0, |v| v.iter().map(|m| m.size).sum())
    }

    fn remove(&mut self, mailbox: &MailboxId, id: &[u8; 32]) -> Option<EnvelopeMeta> {
        let entries = self.mailboxes.get_mut(mailbox)?;
        let pos = entries.iter().position(|m| &m.id == id)?;
        let meta = entries.swap_remove(pos);
        if entries.is_empty() {
            self.mailboxes.remove(mailbox);
        }
        self.total_bytes = self.total_bytes.saturating_sub(meta.size);
        Some(meta)
    }
}

pub struct Store {
    root: PathBuf,
    limits: StoreLimits,
    index: Mutex<Index>,
}

impl Store {
    /// Opens (creating if needed) the spool directory and rebuilds the index, dropping any
    /// envelopes that expired while the server was down.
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
            let mut files = tokio::fs::read_dir(dir.path()).await?;
            while let Some(file) = files.next_entry().await? {
                let name = file.file_name();
                let Some((id, expires_at)) = name.to_str().and_then(parse_file_name) else {
                    // Leftover temp file from an interrupted write.
                    tokio::fs::remove_file(file.path()).await?;
                    continue;
                };
                if expires_at <= now {
                    tokio::fs::remove_file(file.path()).await?;
                    continue;
                }
                let size = file.metadata().await?.len();
                index.insert(
                    mailbox,
                    EnvelopeMeta {
                        id,
                        size,
                        expires_at,
                    },
                );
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

    pub async fn mailbox_exists(&self, mailbox: &MailboxId) -> bool {
        self.index.lock().await.mailboxes.contains_key(mailbox)
    }

    /// Stores `body` under its BLAKE3 hash. Re-uploading identical bytes is a no-op.
    pub async fn put(
        &self,
        mailbox: MailboxId,
        body: &[u8],
        expires_at: u64,
    ) -> Result<EnvelopeMeta, StoreError> {
        let id = *blake3::hash(body).as_bytes();
        let size = u64::try_from(body.len()).map_err(|_| StoreError::DiskFull)?;
        let meta = EnvelopeMeta {
            id,
            size,
            expires_at,
        };

        let mut index = self.index.lock().await;
        if let Some(existing) = index
            .mailboxes
            .get(&mailbox)
            .and_then(|v| v.iter().find(|m| m.id == id))
        {
            return Ok(*existing);
        }
        if index.mailbox_bytes(&mailbox) + size > self.limits.max_mailbox_bytes {
            return Err(StoreError::MailboxFull(self.limits.max_mailbox_bytes));
        }
        if index.total_bytes + size > self.limits.max_total_bytes {
            return Err(StoreError::DiskFull);
        }

        let dir = self.mailbox_dir(&mailbox);
        tokio::fs::create_dir_all(&dir).await?;
        let tmp = dir.join(format!("{}.tmp", hex::encode(id)));
        tokio::fs::write(&tmp, body).await?;
        tokio::fs::rename(&tmp, self.envelope_path(&mailbox, &meta)).await?;
        index.insert(mailbox, meta);
        Ok(meta)
    }

    pub async fn list(&self, mailbox: &MailboxId, now: u64) -> Vec<EnvelopeMeta> {
        let index = self.index.lock().await;
        let mut out: Vec<_> = index
            .mailboxes
            .get(mailbox)
            .map(|v| v.iter().filter(|m| m.expires_at > now).copied().collect())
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
                .and_then(|v| v.iter().find(|m| &m.id == id && m.expires_at > now))
                .ok_or(StoreError::NotFound)?;
            self.envelope_path(mailbox, meta)
        };
        match tokio::fs::read(path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound),
            other => Ok(other?),
        }
    }

    pub async fn delete(&self, mailbox: &MailboxId, id: &[u8; 32]) -> Result<(), StoreError> {
        let mut index = self.index.lock().await;
        let meta = index.remove(mailbox, id).ok_or(StoreError::NotFound)?;
        remove_quietly(&self.envelope_path(mailbox, &meta)).await?;
        if !index.mailboxes.contains_key(mailbox) {
            // Best effort: another envelope may have raced in; the next put recreates it.
            let _ = tokio::fs::remove_dir(self.mailbox_dir(mailbox)).await;
        }
        Ok(())
    }

    /// Deletes every envelope whose TTL has passed. Returns how many were removed.
    pub async fn sweep_expired(&self, now: u64) -> Result<usize, StoreError> {
        let mut index = self.index.lock().await;
        let expired: Vec<(MailboxId, [u8; 32])> = index
            .mailboxes
            .iter()
            .flat_map(|(mb, v)| {
                v.iter()
                    .filter(|m| m.expires_at <= now)
                    .map(|m| (*mb, m.id))
            })
            .collect();
        for (mailbox, id) in &expired {
            if let Some(meta) = index.remove(mailbox, id) {
                remove_quietly(&self.envelope_path(mailbox, &meta)).await?;
            }
        }
        Ok(expired.len())
    }

    pub async fn total_bytes(&self) -> u64 {
        self.index.lock().await.total_bytes
    }
}

async fn remove_quietly(path: &Path) -> Result<(), StoreError> {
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
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const LIMITS: StoreLimits = StoreLimits {
        max_mailbox_bytes: 100,
        max_total_bytes: 150,
    };
    const MB_A: MailboxId = MailboxId([1; 32]);
    const MB_B: MailboxId = MailboxId([2; 32]);

    #[test]
    fn parses_only_well_formed_names() {
        let id = [0xAB; 32];
        assert_eq!(
            parse_file_name(&format!("{}.42", hex::encode(id))),
            Some((id, 42))
        );
        assert_eq!(parse_file_name(&format!("{}.tmp", hex::encode(id))), None);
        assert_eq!(parse_file_name("abc.42"), None);
        assert_eq!(parse_file_name("noext"), None);
    }

    #[tokio::test]
    async fn put_is_idempotent_and_enforces_quotas() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), LIMITS, 0).await?;
        let a = store.put(MB_A, &[1; 60], 100).await?;
        assert_eq!(store.put(MB_A, &[1; 60], 100).await?, a);
        assert_eq!(store.total_bytes().await, 60);
        assert!(matches!(
            store.put(MB_A, &[2; 41], 100).await,
            Err(StoreError::MailboxFull(100))
        ));
        store.put(MB_B, &[3; 90], 100).await?;
        assert!(matches!(
            store.put(MB_B, &[4; 1], 100).await,
            Err(StoreError::DiskFull)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn delete_frees_quota_and_missing_is_not_found() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), LIMITS, 0).await?;
        let meta = store.put(MB_A, &[1; 100], 100).await?;
        store.delete(&MB_A, &meta.id).await?;
        assert!(!store.mailbox_exists(&MB_A).await);
        assert!(matches!(
            store.delete(&MB_A, &meta.id).await,
            Err(StoreError::NotFound)
        ));
        store.put(MB_A, &[2; 100], 100).await?;
        Ok(())
    }

    #[tokio::test]
    async fn expired_envelopes_are_hidden_then_swept() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), LIMITS, 0).await?;
        let short = store.put(MB_A, b"short", 10).await?;
        store.put(MB_A, b"long", 1000).await?;
        assert_eq!(store.list(&MB_A, 10).await.len(), 1);
        assert!(matches!(
            store.get(&MB_A, &short.id, 10).await,
            Err(StoreError::NotFound)
        ));
        assert_eq!(store.sweep_expired(10).await?, 1);
        assert_eq!(store.total_bytes().await, 4);
        Ok(())
    }

    #[tokio::test]
    async fn reopen_rebuilds_index_and_drops_expired_and_temp_files() -> TestResult {
        let dir = tempfile::tempdir()?;
        {
            let store = Store::open(dir.path(), LIMITS, 0).await?;
            store.put(MB_A, b"keep", 1000).await?;
            store.put(MB_A, b"stale", 50).await?;
        }
        let stray = dir.path().join(MB_A.to_hex()).join("deadbeef.tmp");
        tokio::fs::write(&stray, b"partial").await?;

        let store = Store::open(dir.path(), LIMITS, 100).await?;
        let listed = store.list(&MB_A, 100).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(store.get(&MB_A, &listed[0].id, 100).await?, b"keep");
        assert!(!stray.exists());
        Ok(())
    }
}
