//! Length-prefixed frame I/O over iroh QUIC streams, with chunking and size limits.

use iroh::endpoint::{RecvStream, SendStream};
use scrip_proto::frames::{
    ContentWire, MAX_SYNC_UPDATES, MAX_WANT_IDS, PairFrame, SYNC_CHUNK, SyncFrame, decode_frame,
    decode_pair_frame, encode_frame, frame_len,
};
use serde::Serialize;

use crate::error::{CoreError, Result};
use crate::model::{ContentRecord, ItemContent};

fn net<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Net(e.to_string())
}

fn unexpected(frame: &SyncFrame) -> CoreError {
    CoreError::Net(format!("unexpected sync frame: {frame:?}"))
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

    /// Sends records in frames of roughly [`SYNC_CHUNK`] bytes. Returns how many were sent.
    pub async fn send_content(&mut self, records: Vec<ContentWire>) -> Result<usize> {
        let total = records.len();
        let mut batch = Vec::new();
        let mut batch_bytes = 0;
        for record in records {
            batch_bytes += record.body.len() + record.item_id.len() + record.salt.len();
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

pub struct FrameReader(pub RecvStream);

impl FrameReader {
    async fn read_body(&mut self) -> Result<Vec<u8>> {
        let mut header = [0u8; 4];
        self.0.read_exact(&mut header).await.map_err(net)?;
        let mut body = vec![0u8; frame_len(header)?];
        self.0.read_exact(&mut body).await.map_err(net)?;
        Ok(body)
    }

    async fn recv(&mut self) -> Result<SyncFrame> {
        let body = self.read_body().await?;
        decode_frame(&body).map_err(Into::into)
    }

    pub async fn recv_pair(&mut self) -> Result<PairFrame> {
        let body = self.read_body().await?;
        decode_pair_frame(&body).map_err(Into::into)
    }

    pub async fn recv_hello(&mut self) -> Result<Vec<u8>> {
        match self.recv().await? {
            SyncFrame::Hello { version_vector } => Ok(version_vector),
            other => Err(unexpected(&other)),
        }
    }

    pub async fn recv_updates(&mut self) -> Result<Vec<u8>> {
        let mut all = Vec::new();
        loop {
            match self.recv().await? {
                SyncFrame::Updates { data, more } => {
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

    pub async fn recv_content(&mut self) -> Result<Vec<ContentWire>> {
        let mut all = Vec::new();
        loop {
            match self.recv().await? {
                SyncFrame::Content { records, more } => {
                    if all.len() + records.len() > MAX_WANT_IDS {
                        return Err(CoreError::Net("content exceeds what was requested".into()));
                    }
                    all.extend(records);
                    if !more {
                        return Ok(all);
                    }
                }
                other => return Err(unexpected(&other)),
            }
        }
    }

    pub async fn recv_bye(&mut self) -> Result<()> {
        match self.recv().await? {
            SyncFrame::Bye => Ok(()),
            other => Err(unexpected(&other)),
        }
    }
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
