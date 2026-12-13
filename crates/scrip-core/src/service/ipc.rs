//! The local socket between `scrip` and `scripd`: newline-delimited JSON.
//!
//! ```text
//! client → server  Request                       (one line)
//! server → client  Ticket | Prompt …             (pairing only; each Prompt is answered)
//! client → server  Answer                        (one line per Prompt)
//! server → client  Reply                         (one line, then the server closes)
//! ```
//!
//! The socket file is 0600 and every connection's peer credentials must name this user, so
//! only the person who started the daemon can drive it. Lines are capped at [`MAX_LINE`].

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
use tokio::net::{UnixListener, UnixStream};

use super::{Prompter, Request, Response, Service};
use crate::error::{CoreError, Result};
use crate::net::{APPROVAL_TIMEOUT, PairingPrompt};

/// Longest line the server accepts: the largest request (a full scratchpad) even when JSON
/// escaping multiplies its size.
pub const MAX_LINE: usize = 8 * 1024 * 1024;
/// Clients served at once (all of them this user's own; the cap keeps a runaway script from
/// exhausting the daemon's file descriptors).
const MAX_CLIENTS: usize = 64;
/// A client must send its request this quickly.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Longest reply line the client accepts (a feed page holds many clips, JSON-escaped).
pub const MAX_REPLY: usize = 256 * 1024 * 1024;

/// Messages from the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// An invite to pass to the joining device.
    Ticket { ticket: String },
    /// A pairing code to confirm; answer with [`Answer`].
    Prompt {
        peer_id: String,
        peer_name: String,
        code: String,
    },
    /// The request's outcome; the last message.
    Reply {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<Response>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// The client's answer to a [`ServerMessage::Prompt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub approve: bool,
}

fn json<E: std::fmt::Display>(e: E) -> CoreError {
    CoreError::Invalid(format!("bad message: {e}"))
}

fn encode_line<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let mut line = serde_json::to_vec(msg).map_err(json)?;
    line.push(b'\n');
    Ok(line)
}

/// Binds the daemon socket (0600). Refuses while another daemon answers on `path`; a stale
/// socket left by a crash is replaced, but nothing that is not a socket is ever removed.
pub fn bind(path: &Path) -> Result<UnixListener> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(CoreError::Invalid(format!(
                "{} exists and is not a socket",
                path.display()
            )));
        }
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(CoreError::Invalid(format!(
                "a scrip daemon is already listening on {}",
                path.display()
            )));
        }
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serves `service` forever. Each connection runs one request.
pub async fn serve(service: Arc<Service>, listener: UnixListener) {
    let uid = rustix::process::geteuid().as_raw();
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CLIENTS));
    loop {
        // Wait for a free slot before accepting, so excess clients queue in the kernel backlog.
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            // Transient (e.g. out of file descriptors): back off and keep serving.
            Err(e) => {
                tracing::warn!(error = %e, "accepting a client failed");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                continue;
            }
        };
        // Only the daemon's own user may drive it.
        if !stream.peer_cred().is_ok_and(|c| c.uid() == uid) {
            continue;
        }
        let service = service.clone();
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(e) = handle_connection(&service, stream).await {
                tracing::debug!(error = %e, "client connection ended with an error");
            }
        });
    }
}

async fn read_line<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut line = String::new();
    let limit = u64::try_from(MAX_LINE + 1).unwrap_or(u64::MAX);
    let n = reader.take(limit).read_line(&mut line).await?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > MAX_LINE || !line.ends_with('\n') {
        return Err(CoreError::Invalid("message too long".into()));
    }
    Ok(Some(line))
}

async fn handle_connection(service: &Service, stream: UnixStream) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = AsyncBufReader::new(read);
    let Ok(first) = tokio::time::timeout(REQUEST_TIMEOUT, read_line(&mut reader)).await else {
        return Err(CoreError::Invalid("client sent no request".into()));
    };
    let Some(line) = first? else {
        return Ok(());
    };
    let outcome = match serde_json::from_str::<Request>(&line) {
        Ok(request) => {
            let mut prompter = SocketPrompter {
                reader: &mut reader,
                writer: &mut write,
            };
            service.handle(request, &mut prompter).await
        }
        Err(e) => Err(json(e)),
    };
    let reply = match outcome {
        Ok(response) => ServerMessage::Reply {
            ok: Some(response),
            error: None,
        },
        Err(e) => ServerMessage::Reply {
            ok: None,
            error: Some(e.to_string()),
        },
    };
    write.write_all(&encode_line(&reply)?).await?;
    write.shutdown().await?;
    Ok(())
}

struct SocketPrompter<'a, R> {
    reader: &'a mut R,
    writer: &'a mut tokio::net::unix::OwnedWriteHalf,
}

impl<R: tokio::io::AsyncBufRead + Unpin + Send> Prompter for SocketPrompter<'_, R> {
    async fn ticket(&mut self, ticket: &str) -> Result<()> {
        let msg = ServerMessage::Ticket {
            ticket: ticket.to_owned(),
        };
        self.writer.write_all(&encode_line(&msg)?).await?;
        Ok(())
    }

    async fn confirm(&mut self, prompt: &PairingPrompt) -> bool {
        let msg = ServerMessage::Prompt {
            peer_id: prompt.peer_id.clone(),
            peer_name: prompt.peer_name.clone(),
            code: prompt.code.clone(),
        };
        let Ok(line) = encode_line(&msg) else {
            return false;
        };
        if self.writer.write_all(&line).await.is_err() {
            return false;
        }
        // Anything but an explicit approval in time (a hang-up, garbage, silence) declines.
        match tokio::time::timeout(APPROVAL_TIMEOUT, read_line(self.reader)).await {
            Ok(Ok(Some(line))) => serde_json::from_str::<Answer>(&line).is_ok_and(|a| a.approve),
            _ => false,
        }
    }

    async fn closed(&mut self) {
        // The client sends nothing between its request and a prompt, so any read completing
        // (end of stream, or unexpected bytes) means it is gone.
        let mut byte = [0u8; 1];
        let _ = self.reader.read(&mut byte).await;
    }
}

/// Refuses a socket served by another user (a planted socket in a shared directory would
/// otherwise receive every clip sent to it).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn check_server_owner(stream: &std::os::unix::net::UnixStream) -> Result<()> {
    let cred = rustix::net::sockopt::socket_peercred(stream).map_err(std::io::Error::from)?;
    if cred.uid != rustix::process::geteuid() {
        return Err(CoreError::Invalid(
            "the scrip socket belongs to another user; refusing to use it".into(),
        ));
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn check_server_owner(_stream: &std::os::unix::net::UnixStream) -> Result<()> {
    Ok(())
}

/// What the client shows the person while a request runs.
pub trait ClientPrompts {
    fn ticket(&mut self, ticket: &str);
    /// `true` only if the person confirms the other device shows `code`.
    fn confirm(&mut self, peer_id: &str, peer_name: &str, code: &str) -> bool;
}

/// Sends one request over a blocking connection and returns its response.
pub fn call(socket: &Path, request: &Request, prompts: &mut dyn ClientPrompts) -> Result<Response> {
    let stream = std::os::unix::net::UnixStream::connect(socket).map_err(|e| {
        CoreError::Invalid(format!(
            "cannot reach scripd at {} ({e}); is it running?",
            socket.display()
        ))
    })?;
    check_server_owner(&stream)?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    writer.write_all(&encode_line(request)?)?;
    loop {
        let mut line = String::new();
        let limit = u64::try_from(MAX_REPLY + 1).unwrap_or(u64::MAX);
        let n = std::io::Read::take(&mut reader, limit).read_line(&mut line)?;
        if n == 0 {
            return Err(CoreError::Invalid("scripd closed the connection".into()));
        }
        if line.len() > MAX_REPLY {
            return Err(CoreError::Invalid("reply too long".into()));
        }
        match serde_json::from_str::<ServerMessage>(&line).map_err(json)? {
            ServerMessage::Ticket { ticket } => prompts.ticket(&ticket),
            ServerMessage::Prompt {
                peer_id,
                peer_name,
                code,
            } => {
                let approve = prompts.confirm(&peer_id, &peer_name, &code);
                writer.write_all(&encode_line(&Answer { approve })?)?;
            }
            ServerMessage::Reply { ok: Some(r), .. } => return Ok(r),
            ServerMessage::Reply { error, .. } => {
                return Err(CoreError::Invalid(
                    error.unwrap_or_else(|| "request failed".into()),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_messages_round_trip() -> Result<()> {
        let messages = [
            ServerMessage::Ticket {
                ticket: "scrip://pair/abc".into(),
            },
            ServerMessage::Prompt {
                peer_id: "ab".into(),
                peer_name: "phone".into(),
                code: "123-456".into(),
            },
            ServerMessage::Reply {
                ok: Some(Response::Done),
                error: None,
            },
            ServerMessage::Reply {
                ok: None,
                error: Some("nope".into()),
            },
        ];
        for m in messages {
            let line = encode_line(&m)?;
            assert_eq!(line.last(), Some(&b'\n'));
            let back: ServerMessage = serde_json::from_slice(&line).map_err(json)?;
            assert_eq!(back, m);
        }
        Ok(())
    }

    #[tokio::test]
    async fn oversized_and_unterminated_lines_are_refused() -> Result<()> {
        let mut ok = AsyncBufReader::new(&b"{\"op\":\"status\"}\n"[..]);
        assert!(read_line(&mut ok).await?.is_some());
        let mut empty = AsyncBufReader::new(&b""[..]);
        assert!(read_line(&mut empty).await?.is_none());
        let big = vec![b'a'; MAX_LINE + 10];
        let mut huge = AsyncBufReader::new(&big[..]);
        assert!(read_line(&mut huge).await.is_err());
        let mut cut = AsyncBufReader::new(&b"{\"op\""[..]);
        assert!(read_line(&mut cut).await.is_err());
        Ok(())
    }

    #[test]
    fn bind_never_removes_a_regular_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scrip.sock");
        std::fs::write(&path, b"keep me")?;
        assert!(bind(&path).is_err());
        assert_eq!(std::fs::read(&path)?, b"keep me");
        Ok(())
    }
}
