//! Length-prefixed frame I/O over iroh QUIC streams, with chunking and size limits.

use std::collections::HashSet;

use iroh::endpoint::{RecvStream, SendStream};
use scrip_proto::frames::{
    ContentWire, MAX_FRAME_LEN, MAX_HANDSHAKE_FRAME, MAX_ROTATE_FRAME, MAX_ROTATION_STEPS,
    MAX_SECRET_EPOCHS, MAX_SYNC_CONTENT, MAX_SYNC_UPDATES, MAX_WANT_IDS, PairFrame, RotationStep,
    SYNC_CHUNK, SecretProof, SyncFrame, decode_frame, decode_pair_frame, encode_frame, frame_len,
};
use scrip_proto::{AdmissionRecord, RemovalRecord};
use serde::Serialize;

use crate::doc::is_item_id;
use crate::error::{CoreError, Result};
use crate::model::{ContentRecord, ItemContent, MAX_CONTENT_RECORD};

/// Bytes read per step while filling a frame body.
const READ_STEP: usize = 64 * 1024;
/// What the inviter reads from a joiner it has not admitted (a token and a name, or a
/// decision); anything larger is hostile.
const MAX_PAIR_REQUEST: usize = 1024;
/// What the joiner reads from the inviter it dialled: up to an acceptance carrying the
/// inviter's secrets and ledger.
const MAX_PAIR_REPLY: usize = MAX_ROTATE_FRAME + 4 * 1024;
/// Most chunks one chunked message may use (honest peers stay far below this).
const MAX_CHUNKS: usize = 1024;

fn net<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Net(e.to_string())
}

/// Names the frame kind only: frames can carry user data and be megabytes long.
fn unexpected(frame: &SyncFrame) -> CoreError {
    let kind = match frame {
        SyncFrame::Challenge { .. } => "Challenge",
        SyncFrame::Proof { .. } => "Proof",
        SyncFrame::Hello { .. } => "Hello",
        SyncFrame::Updates { .. } => "Updates",
        SyncFrame::Want { .. } => "Want",
        SyncFrame::Content { .. } => "Content",
        SyncFrame::Burned { .. } => "Burned",
        SyncFrame::Bye { .. } => "Bye",
        SyncFrame::Ledger { .. } => "Ledger",
        SyncFrame::Rotate { .. } => "Rotate",
        SyncFrame::Leave => "Leave",
        SyncFrame::Left { .. } => "Left",
    };
    CoreError::Net(format!("unexpected sync frame: {kind}"))
}

pub struct FrameWriter(pub SendStream);

impl FrameWriter {
    pub async fn send<T: Serialize>(&mut self, frame: &T) -> Result<()> {
        self.0.write_all(&encode_frame(frame)?).await.map_err(net)
    }

    pub fn finish(&mut self) {
        // The peer may already have gone; nothing useful to do on error.
        let _ = self.0.finish();
    }

    pub async fn send_updates(&mut self, data: &[u8]) -> Result<()> {
        let mut chunks = data.chunks(SYNC_CHUNK).peekable();
        if chunks.peek().is_none() {
            return self
                .send(&SyncFrame::Updates {
                    data: Vec::new(),
                    more: false,
                })
                .await;
        }
        while let Some(chunk) = chunks.next() {
            self.send(&SyncFrame::Updates {
                data: chunk.to_vec(),
                more: chunks.peek().is_some(),
            })
            .await?;
        }
        Ok(())
    }

    /// Sends the burned set in frames of at most [`MAX_WANT_IDS`] ids (capped overall).
    /// Sends one proof per secret epoch this device still accepts.
    pub async fn send_proof(&mut self, nonce: &[u8; 32], proofs: &[SecretProof]) -> Result<()> {
        if proofs.len() > MAX_SECRET_EPOCHS {
            return Err(CoreError::Net("too many secret proofs".into()));
        }
        self.send(&SyncFrame::Proof {
            nonce: *nonce,
            proofs: proofs.to_vec(),
        })
        .await
    }

    /// Sends this device's signed ledger records (no secrets).
    pub async fn send_ledger(
        &mut self,
        admissions: Vec<AdmissionRecord>,
        removals: Vec<RemovalRecord>,
    ) -> Result<()> {
        self.send(&SyncFrame::Ledger {
            admissions,
            removals,
        })
        .await
    }

    /// Sends the secrets of the adopted chain (possibly none).
    pub async fn send_rotate(&mut self, steps: &[RotationStep]) -> Result<()> {
        if steps.len() > MAX_ROTATION_STEPS {
            return Err(CoreError::Net("rotation chain too long".into()));
        }
        self.send(&SyncFrame::Rotate {
            steps: steps.to_vec(),
        })
        .await
    }

    /// Asks the peer to remove this device from the mesh.
    pub async fn send_leave(&mut self) -> Result<()> {
        self.send(&SyncFrame::Leave).await
    }

    /// Answers a leave request with the epoch this device rotated to.
    pub async fn send_left(&mut self, epoch: u64) -> Result<()> {
        self.send(&SyncFrame::Left { epoch }).await
    }

    pub async fn send_burned(&mut self, ids: &[String]) -> Result<()> {
        let ids = &ids[..ids.len().min(MAX_SYNC_BURNS)];
        let mut chunks = ids.chunks(MAX_WANT_IDS).peekable();
        if chunks.peek().is_none() {
            return self
                .send(&SyncFrame::Burned {
                    item_ids: Vec::new(),
                    more: false,
                })
                .await;
        }
        while let Some(chunk) = chunks.next() {
            self.send(&SyncFrame::Burned {
                item_ids: chunk.to_vec(),
                more: chunks.peek().is_some(),
            })
            .await?;
        }
        Ok(())
    }

    /// Sends records in frames of roughly [`SYNC_CHUNK`] bytes, stopping before the total
    /// would exceed [`MAX_SYNC_CONTENT`] (the rest goes in a later sync). Returns how many
    /// were sent.
    pub async fn send_content(&mut self, records: Vec<ContentWire>) -> Result<usize> {
        let mut total = 0;
        let mut total_bytes = 0;
        let mut batch = Vec::new();
        let mut batch_bytes = 0;
        for record in records {
            let size = wire_size(&record);
            if total_bytes + size > MAX_SYNC_CONTENT {
                break;
            }
            total_bytes += size;
            total += 1;
            batch_bytes += size;
            batch.push(record);
            if batch_bytes >= SYNC_CHUNK {
                self.send(&SyncFrame::Content {
                    records: std::mem::take(&mut batch),
                    more: true,
                })
                .await?;
                batch_bytes = 0;
            }
        }
        self.send(&SyncFrame::Content {
            records: batch,
            more: false,
        })
        .await?;
        Ok(total)
    }
}

/// Most burned ids accepted from a peer in one sync.
pub const MAX_SYNC_BURNS: usize = 200_000;

pub struct FrameReader(pub RecvStream);

impl FrameReader {
    /// Reads one frame body of at most `max` bytes. Memory grows only as bytes actually
    /// arrive, so a peer cannot make us allocate a large buffer by announcing a large length.
    async fn read_body(&mut self, max: usize) -> Result<Vec<u8>> {
        let mut header = [0u8; 4];
        self.0.read_exact(&mut header).await.map_err(net)?;
        let len = frame_len(header)?;
        if len > max {
            return Err(CoreError::Net(format!(
                "frame of {len} bytes exceeds {max}"
            )));
        }
        let mut body = Vec::with_capacity(len.min(READ_STEP));
        let mut chunk = vec![0u8; READ_STEP.min(len)];
        while body.len() < len {
            let want = (len - body.len()).min(READ_STEP);
            self.0.read_exact(&mut chunk[..want]).await.map_err(net)?;
            body.extend_from_slice(&chunk[..want]);
        }
        Ok(body)
    }

    async fn recv(&mut self) -> Result<SyncFrame> {
        let body = self.read_body(MAX_FRAME_LEN).await?;
        decode_frame(&body).map_err(Into::into)
    }

    /// Reads a frame from a joiner (small: it is not admitted yet).
    pub async fn recv_pair(&mut self) -> Result<PairFrame> {
        let body = self.read_body(MAX_PAIR_REQUEST).await?;
        decode_pair_frame(&body).map_err(Into::into)
    }

    /// Reads a frame from the inviter this device dialled (up to an acceptance with a ledger).
    pub async fn recv_pair_reply(&mut self) -> Result<PairFrame> {
        let body = self.read_body(MAX_PAIR_REPLY).await?;
        decode_pair_frame(&body).map_err(Into::into)
    }

    async fn recv_handshake(&mut self) -> Result<SyncFrame> {
        let body = self.read_body(MAX_HANDSHAKE_FRAME).await?;
        decode_frame(&body).map_err(Into::into)
    }

    pub async fn recv_challenge(&mut self) -> Result<[u8; 32]> {
        match self.recv_handshake().await? {
            SyncFrame::Challenge { nonce } => Ok(nonce),
            other => Err(unexpected(&other)),
        }
    }

    /// Returns the peer's nonce and one proof per secret epoch it still accepts (at most
    /// [`MAX_SECRET_EPOCHS`], enforced while decoding).
    pub async fn recv_proof(&mut self) -> Result<([u8; 32], Vec<SecretProof>)> {
        match self.recv_handshake().await? {
            SyncFrame::Proof { nonce, proofs } => Ok((nonce, proofs)),
            other => Err(unexpected(&other)),
        }
    }

    /// Receives a peer's ledger records (read only after its proof verified, bounded by
    /// [`MAX_ROTATE_FRAME`]).
    pub async fn recv_ledger(&mut self) -> Result<(Vec<AdmissionRecord>, Vec<RemovalRecord>)> {
        let body = self.read_body(MAX_ROTATE_FRAME).await?;
        match decode_frame(&body)? {
            SyncFrame::Ledger {
                admissions,
                removals,
            } => Ok((admissions, removals)),
            other => Err(unexpected(&other)),
        }
    }

    /// Receives a peer's chain secrets (possibly none).
    pub async fn recv_rotate(&mut self) -> Result<Vec<RotationStep>> {
        match self.recv_handshake().await? {
            SyncFrame::Rotate { steps } => Ok(steps),
            other => Err(unexpected(&other)),
        }
    }

    /// Receives the first frame after the handshake: either a leave request or the usual
    /// `Hello` (whose version vector is returned). The peer has proven its membership by now,
    /// so this is read under the ordinary [`MAX_FRAME_LEN`]: a version vector grows with every
    /// Loro peer a mesh has ever had.
    pub async fn recv_after_proof(&mut self) -> Result<AfterProof> {
        match self.recv().await? {
            SyncFrame::Leave => Ok(AfterProof::Leave),
            SyncFrame::Hello { version_vector } => Ok(AfterProof::Hello(version_vector)),
            other => Err(unexpected(&other)),
        }
    }

    /// Receives the responder's answer to a leave request.
    pub async fn recv_left(&mut self) -> Result<u64> {
        match self.recv_handshake().await? {
            SyncFrame::Left { epoch } => Ok(epoch),
            other => Err(unexpected(&other)),
        }
    }

    pub async fn recv_hello(&mut self) -> Result<Vec<u8>> {
        match self.recv().await? {
            SyncFrame::Hello { version_vector } => Ok(version_vector),
            other => Err(unexpected(&other)),
        }
    }

    pub async fn recv_updates(&mut self) -> Result<Vec<u8>> {
        let mut all = Vec::new();
        let mut chunks = 0usize;
        loop {
            match self.recv().await? {
                SyncFrame::Updates { data, more } => {
                    chunks += 1;
                    if (more && data.is_empty()) || chunks > MAX_CHUNKS {
                        return Err(CoreError::Net("malformed update stream".into()));
                    }
                    if all.len() + data.len() > MAX_SYNC_UPDATES {
                        return Err(CoreError::Net("sync updates exceed limit".into()));
                    }
                    all.extend_from_slice(&data);
                    if !more {
                        return Ok(all);
                    }
                }
                other => return Err(unexpected(&other)),
            }
        }
    }

    pub async fn recv_want(&mut self) -> Result<Vec<String>> {
        match self.recv().await? {
            SyncFrame::Want { item_ids } if item_ids.len() <= MAX_WANT_IDS => Ok(item_ids),
            SyncFrame::Want { .. } => Err(CoreError::Net("want list exceeds limit".into())),
            other => Err(unexpected(&other)),
        }
    }

    /// Receives requested content. Records for ids not in `requested`, duplicates, records
    /// over [`MAX_CONTENT_RECORD`], and totals over [`MAX_SYNC_CONTENT`] are rejected as they
    /// arrive.
    pub async fn recv_content(&mut self, requested: &[String]) -> Result<Vec<ContentWire>> {
        let mut outstanding: HashSet<&str> = requested.iter().map(String::as_str).collect();
        let mut all = Vec::new();
        let mut bytes = 0usize;
        let mut chunks = 0usize;
        loop {
            match self.recv().await? {
                SyncFrame::Content { records, more } => {
                    chunks += 1;
                    if (more && records.is_empty()) || chunks > MAX_CHUNKS {
                        return Err(CoreError::Net("malformed content stream".into()));
                    }
                    for record in records {
                        let size = wire_size(&record);
                        if size > MAX_CONTENT_RECORD || !outstanding.remove(record.item_id.as_str())
                        {
                            return Err(CoreError::Net(
                                "peer sent content that was not requested".into(),
                            ));
                        }
                        bytes += size;
                        if bytes > MAX_SYNC_CONTENT {
                            return Err(CoreError::Net("sync content exceeds limit".into()));
                        }
                        all.push(record);
                    }
                    if !more {
                        return Ok(all);
                    }
                }
                other => return Err(unexpected(&other)),
            }
        }
    }

    pub async fn recv_bye(&mut self) -> Result<[u8; 32]> {
        match self.recv().await? {
            SyncFrame::Bye { state_digest } => Ok(state_digest),
            other => Err(unexpected(&other)),
        }
    }

    /// Receives the peer's burned set (chunked), capped at [`MAX_SYNC_BURNS`] ids.
    pub async fn recv_burned(&mut self) -> Result<Vec<String>> {
        let mut all = Vec::new();
        let mut chunks = 0usize;
        loop {
            match self.recv().await? {
                SyncFrame::Burned { item_ids, more } => {
                    chunks += 1;
                    if (more && item_ids.is_empty())
                        || chunks > MAX_CHUNKS
                        || all.len() + item_ids.len() > MAX_SYNC_BURNS
                    {
                        return Err(CoreError::Net("malformed burn list".into()));
                    }
                    // Ids that are not canonical item ids match nothing, so they are dropped
                    // rather than failing the sync (an older or hostile peer may send them).
                    all.extend(item_ids.into_iter().filter(|id| is_item_id(id)));
                    if !more {
                        return Ok(all);
                    }
                }
                other => return Err(unexpected(&other)),
            }
        }
    }
}

/// What follows the membership proofs on the initiator's side.
pub enum AfterProof {
    /// The initiator is leaving the mesh.
    Leave,
    /// The initiator's version vector.
    Hello(Vec<u8>),
}

fn wire_size(record: &ContentWire) -> usize {
    record.body.len() + record.item_id.len() + record.salt.len()
}

pub fn content_to_wire(item_id: &str, rec: &ContentRecord) -> Option<ContentWire> {
    Some(ContentWire {
        item_id: item_id.to_owned(),
        salt: rec.salt.clone(),
        body: serde_json::to_string(&rec.content).ok()?,
    })
}

/// Parses a wire record; malformed JSON is dropped (the engine re-validates the rest).
pub fn content_from_wire(w: ContentWire) -> Option<(String, ContentRecord)> {
    let content: ItemContent = serde_json::from_str(&w.body).ok()?;
    Some((
        w.item_id,
        ContentRecord {
            salt: w.salt,
            content,
        },
    ))
}
