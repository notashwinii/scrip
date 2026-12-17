//! The local socket between `scrip` and `scripd`: newline-delimited JSON.
//!
//! ```text
//! client → server  Request                       (one line)
//! client → server  Body                          (AddFile and GuestAddFile only)
//! server → client  Ticket | Prompt …             (pairing only; each Prompt is answered)
//! client → server  Answer                        (one line per Prompt)
//! server → client  File, then exactly `size` raw bytes   (ReadFile only)
//! server → client  Reply                         (one line, then the server closes)
//! ```
//!
//! A `Body` is a sequence of frames, each a big-endian `u32` length then that many bytes (at
//! most [`MAX_BODY_FRAME`]), ended by a zero-length frame. The terminator makes truncation
//! detectable: a client that dies mid-file leaves no item behind. Files therefore stream through
//! the socket in both directions and are never held in memory whole, and the daemon never opens
//! or writes a path chosen by the client.
//!
//! The socket file is 0600 and every connection's peer credentials must name this user, so
//! only the person who started the daemon can drive it. Lines are capped at [`MAX_LINE`].

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader as AsyncBufReader,
};
use tokio::net::{UnixListener, UnixStream};

use super::{Prompter, Request, Response, Service};
use crate::error::{CoreError, Result};
use crate::model::Item;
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
/// Largest frame of a request body.
pub const MAX_BODY_FRAME: usize = 1024 * 1024;
/// Bytes the client puts in each body frame.
const BODY_CHUNK: usize = 256 * 1024;
/// A client streaming a body may pause this long between frames, and a client reading a file
/// may stall the daemon's writes this long.
const BODY_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// Longest a whole file upload or download over the socket may take.
const FILE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);
/// After refusing an upload, the daemon reads and discards the rest of the body for at most
/// this long (or this many bytes), so the client gets to read the refusal instead of a reset.
const DRAIN_TIME: std::time::Duration = std::time::Duration::from_secs(10);
const DRAIN_BYTES: u64 = 4 * MAX_BODY_FRAME as u64;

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
    /// This device's person approved; the other device has not answered yet.
    Waiting { peer_name: String },
    /// A file's bytes follow this line: exactly `size` of them.
    File { item: Box<Item>, size: u64 },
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
    let mut drain = false;
    let outcome = match serde_json::from_str::<Request>(&line) {
        Ok(Request::AddFile { name }) => {
            let added =
                tokio::time::timeout(FILE_DEADLINE, receive_file(service, &name, &mut reader))
                    .await
                    .unwrap_or_else(|_| Err(CoreError::Invalid("the upload took too long".into())));
            drain = added.is_err();
            added
        }
        Ok(Request::GuestAddFile { room, name }) => {
            let added = tokio::time::timeout(
                FILE_DEADLINE,
                receive_guest_file(service, &room, &name, &mut reader),
            )
            .await
            .unwrap_or_else(|_| Err(CoreError::Invalid("the upload took too long".into())));
            drain = added.is_err();
            added
        }
        Ok(Request::ReadFile { id }) => {
            // A client that hangs up (e.g. Ctrl-C on `grab`) cancels the request, including an
            // on-demand download from another device.
            let sending =
                tokio::time::timeout(FILE_DEADLINE, send_file_bytes(service, &id, &mut write));
            tokio::select! {
                sent = sending => sent
                    .map_err(|_| CoreError::Invalid("the download took too long".into()))??,
                () = client_gone(&mut reader) => return Ok(()),
            }
        }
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
    if drain {
        // Closing with unread data would reset the connection and lose the reply.
        let mut rest = (&mut reader).take(DRAIN_BYTES);
        let _ = tokio::time::timeout(
            DRAIN_TIME,
            tokio::io::copy(&mut rest, &mut tokio::io::sink()),
        )
        .await;
    }
    Ok(())
}

/// Resolves when the client closes its side (it sends nothing while waiting for a file).
async fn client_gone<R: AsyncRead + Unpin>(reader: &mut R) {
    let mut byte = [0u8; 1];
    let _ = reader.read(&mut byte).await;
}

/// Streams a request body into a new file item.
async fn receive_file<R: AsyncRead + Unpin>(
    service: &Service,
    name: &str,
    reader: &mut R,
) -> Result<Response> {
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    let body = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    let (_, added) = tokio::join!(pump_body(reader, tx), service.add_file(name, body));
    Ok(Response::Item { item: added? })
}

/// Reads a request body (at most one guest card's worth of bytes) and puts it into a guest
/// room as one file.
async fn receive_guest_file<R: AsyncRead + Unpin>(
    service: &Service,
    room: &str,
    name: &str,
    reader: &mut R,
) -> Result<Response> {
    let cap = scrip_proto::guest::MAX_CARD_FILE;
    let mut bytes = Vec::new();
    loop {
        match tokio::time::timeout(BODY_IDLE_TIMEOUT, read_frame(reader)).await {
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => {
                if bytes.len() + chunk.len() > cap {
                    return Err(CoreError::Invalid(format!(
                        "a guest room item holds at most {}",
                        crate::files::format_size(u64::try_from(cap).unwrap_or(u64::MAX))
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => {
                return Err(CoreError::Invalid(
                    "the client stopped sending the file".into(),
                ));
            }
        }
    }
    service.guest_add_file(room, name, bytes).await
}

/// Forwards body frames into `tx` until the terminator, an error (forwarded, ending the import),
/// or the receiver going away.
async fn pump_body<R: AsyncRead + Unpin>(
    reader: &mut R,
    tx: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
) {
    loop {
        let chunk = match tokio::time::timeout(BODY_IDLE_TIMEOUT, read_frame(reader)).await {
            Ok(Ok(None)) => return,
            Ok(Ok(Some(bytes))) => Ok(bytes),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the client stopped sending the file",
            )),
        };
        let failed = chunk.is_err();
        if tx.send(chunk).await.is_err() || failed {
            return;
        }
    }
}

/// One body frame; `None` for the terminator.
async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Option<Bytes>> {
    let mut len = [0u8; 4];
    reader.read_exact(&mut len).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            std::io::Error::new(e.kind(), "the file ended early")
        } else {
            e
        }
    })?;
    let len = usize::try_from(u32::from_be_bytes(len)).unwrap_or(usize::MAX);
    if len == 0 {
        return Ok(None);
    }
    if len > MAX_BODY_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "body frame too large",
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(Bytes::from(buf)))
}

/// Sends a file's bytes ahead of the reply. The outer error means the connection is unusable
/// (it is then dropped, and the client sees a short file); the inner one is the request's
/// outcome.
async fn send_file_bytes(
    service: &Service,
    id: &str,
    write: &mut tokio::net::unix::OwnedWriteHalf,
) -> Result<Result<Response>> {
    let (item, blob, reader) = match service.open_file(id).await {
        Ok(opened) => opened,
        Err(e) => return Ok(Err(e)),
    };
    let header = ServerMessage::File {
        item: Box::new(item.clone()),
        size: blob.size,
    };
    write.write_all(&encode_line(&header)?).await?;
    let mut reader = reader.take(blob.size);
    let mut buf = vec![0u8; BODY_CHUNK];
    let mut sent = 0u64;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        tokio::time::timeout(BODY_IDLE_TIMEOUT, write.write_all(&buf[..n]))
            .await
            .map_err(|_| CoreError::Invalid("the client stopped reading the file".into()))??;
        sent += u64::try_from(n).unwrap_or(u64::MAX);
    }
    if sent < blob.size {
        // The client expects exactly `size` bytes before the reply: pad them, then say the
        // file is broken (the client discards what it received).
        let zeros = vec![0u8; BODY_CHUNK];
        let mut missing = blob.size - sent;
        while missing > 0 {
            let n = usize::try_from(missing).map_or(BODY_CHUNK, |m| m.min(BODY_CHUNK));
            tokio::time::timeout(BODY_IDLE_TIMEOUT, write.write_all(&zeros[..n]))
                .await
                .map_err(|_| CoreError::Invalid("the client stopped reading the file".into()))??;
            missing -= u64::try_from(n).unwrap_or(missing);
        }
        return Ok(Err(CoreError::Blob("the stored file is incomplete".into())));
    }
    Ok(Ok(Response::Item { item }))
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

    async fn waiting(&mut self, peer_name: &str) {
        let msg = ServerMessage::Waiting {
            peer_name: peer_name.to_owned(),
        };
        if let Ok(line) = encode_line(&msg) {
            let _ = self.writer.write_all(&line).await;
        }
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
    /// This device's person approved; the other device's answer is still pending.
    fn waiting(&mut self, _peer_name: &str) {}
}

/// Where the client writes a file's bytes as they arrive.
pub trait FileSink {
    /// Called once the daemon has the file ready: `size` bytes of `item` follow.
    fn begin(&mut self, item: &Item, size: u64) -> Result<&mut dyn Write>;
}

/// Prompts for requests that never pair: show nothing, approve nothing.
struct NoClientPrompts;

impl ClientPrompts for NoClientPrompts {
    fn ticket(&mut self, _ticket: &str) {}

    fn confirm(&mut self, _peer_id: &str, _peer_name: &str, _code: &str) -> bool {
        false
    }
}

fn connect(socket: &Path) -> Result<std::os::unix::net::UnixStream> {
    let stream = std::os::unix::net::UnixStream::connect(socket).map_err(|e| {
        CoreError::Invalid(format!(
            "cannot reach scripd at {} ({e}); is it running?",
            socket.display()
        ))
    })?;
    check_server_owner(&stream)?;
    Ok(stream)
}

/// Sends one request over a blocking connection and returns its response.
pub fn call(socket: &Path, request: &Request, prompts: &mut dyn ClientPrompts) -> Result<Response> {
    call_cancellable(socket, request, prompts, &Cancel::default())
}

/// Lets another thread abandon a blocking [`call_cancellable`], e.g. when the person closes an
/// invite. The connection is shut down, which the daemon sees as the client leaving: a waiting
/// invite is withdrawn and a join stops.
#[derive(Debug, Default)]
pub struct Cancel {
    cancelled: std::sync::atomic::AtomicBool,
    stream: std::sync::Mutex<Option<std::os::unix::net::UnixStream>>,
}

impl Cancel {
    /// Abandons the call using this handle (now, or as soon as it connects).
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let stream = self.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(stream) = stream {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Keeps a handle on the connection; shuts it down at once if already cancelled.
    fn track(&self, stream: &std::os::unix::net::UnixStream) -> Result<()> {
        let mut slot = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Err(cancelled());
        }
        *slot = Some(stream.try_clone()?);
        Ok(())
    }
}

fn cancelled() -> CoreError {
    CoreError::Invalid("cancelled".into())
}

/// [`call`], abandoned when `cancel` is triggered (the call then fails with "cancelled").
pub fn call_cancellable(
    socket: &Path,
    request: &Request,
    prompts: &mut dyn ClientPrompts,
    cancel: &Cancel,
) -> Result<Response> {
    call_inner(socket, request, prompts, cancel, None)
}

/// [`call`] for a request that needs no person, giving up when the daemon stays silent for
/// `idle` (any one read or write waiting that long). The error then says scripd did not answer.
/// Not for pairing, whose questions wait on a person.
pub fn call_with_timeout(socket: &Path, request: &Request, idle: Duration) -> Result<Response> {
    call_inner(
        socket,
        request,
        &mut NoClientPrompts,
        &Cancel::default(),
        Some(idle),
    )
    .map_err(|e| match e {
        CoreError::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            CoreError::Invalid(format!("{NO_ANSWER} within {} s", idle.as_secs().max(1)))
        }
        other => other,
    })
}

/// How [`call_with_timeout`] reports a silent daemon (clients match on this prefix).
pub const NO_ANSWER: &str = "scripd did not answer";

fn call_inner(
    socket: &Path,
    request: &Request,
    prompts: &mut dyn ClientPrompts,
    cancel: &Cancel,
    idle: Option<Duration>,
) -> Result<Response> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let stream = connect(socket)?;
    stream.set_read_timeout(idle)?;
    stream.set_write_timeout(idle)?;
    cancel.track(&stream)?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let result = writer
        .write_all(&encode_line(request)?)
        .map_err(CoreError::from)
        .and_then(|()| read_replies(&mut reader, &mut writer, prompts, None));
    match result {
        Err(_) if cancel.is_cancelled() => Err(cancelled()),
        other => other,
    }
}

/// Adds a file item named `name` whose bytes are read from `source` and streamed to the daemon.
pub fn send_file(socket: &Path, name: &str, source: &mut dyn Read) -> Result<Response> {
    let request = Request::AddFile {
        name: name.to_owned(),
    };
    send_with_body(socket, &request, source)
}

/// Puts a file named `name`, read from `source`, into guest room `room`.
pub fn send_guest_file(
    socket: &Path,
    room: &str,
    name: &str,
    source: &mut dyn Read,
) -> Result<Response> {
    let request = Request::GuestAddFile {
        room: room.to_owned(),
        name: name.to_owned(),
    };
    send_with_body(socket, &request, source)
}

/// Sends a request whose body (read from `source`) follows it.
fn send_with_body(socket: &Path, request: &Request, source: &mut dyn Read) -> Result<Response> {
    let stream = connect(socket)?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    writer.write_all(&encode_line(request)?)?;
    let sent = match write_body(&mut writer, source) {
        // The file could not be read here: end the body without a terminator (the daemon then
        // discards what it got) and report the real cause at once.
        Err(BodyError::Source(e)) => {
            let _ = writer.shutdown(std::net::Shutdown::Write);
            return Err(CoreError::Invalid(format!("reading the file failed: {e}")));
        }
        Err(BodyError::Socket(e)) => Err(e),
        Ok(()) => Ok(()),
    };
    // The daemon may have refused early (e.g. a file over the limit): its reply says why.
    let reply = read_replies(&mut reader, &mut writer, &mut NoClientPrompts, None);
    match (sent, reply) {
        (_, Err(CoreError::Invalid(msg))) if msg != "scripd closed the connection" => {
            Err(CoreError::Invalid(msg))
        }
        (Err(e), _) => Err(e),
        (Ok(()), reply) => reply,
    }
}

/// Why writing a body stopped.
#[derive(Debug)]
enum BodyError {
    /// Reading the local source failed.
    Source(std::io::Error),
    /// Writing to the daemon failed.
    Socket(CoreError),
}

/// Writes `source` as body frames, then the terminator.
fn write_body(writer: &mut impl Write, source: &mut dyn Read) -> Result<(), BodyError> {
    let socket = |e: std::io::Error| BodyError::Socket(e.into());
    let mut buf = vec![0u8; BODY_CHUNK];
    loop {
        let n = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(BodyError::Source(e)),
        };
        let len = u32::try_from(n)
            .map_err(|_| BodyError::Socket(CoreError::Invalid("chunk too large".into())))?;
        writer.write_all(&len.to_be_bytes()).map_err(socket)?;
        writer.write_all(&buf[..n]).map_err(socket)?;
    }
    writer.write_all(&0u32.to_be_bytes()).map_err(socket)?;
    writer.flush().map_err(socket)?;
    Ok(())
}

/// Reads a file item's bytes into the writer `sink` provides (the daemon fetches them from
/// another device first if needed). Fails if fewer bytes arrive than announced.
pub fn read_file(socket: &Path, id: &str, sink: &mut dyn FileSink) -> Result<Item> {
    let stream = connect(socket)?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let request = Request::ReadFile { id: id.to_owned() };
    writer.write_all(&encode_line(&request)?)?;
    match read_replies(&mut reader, &mut writer, &mut NoClientPrompts, Some(sink))? {
        Response::Item { item } => Ok(item),
        _ => Err(CoreError::Invalid("unexpected reply from scripd".into())),
    }
}

fn read_replies(
    reader: &mut BufReader<std::os::unix::net::UnixStream>,
    writer: &mut std::os::unix::net::UnixStream,
    prompts: &mut dyn ClientPrompts,
    mut sink: Option<&mut dyn FileSink>,
) -> Result<Response> {
    loop {
        let mut line = String::new();
        let limit = u64::try_from(MAX_REPLY + 1).unwrap_or(u64::MAX);
        let n = std::io::Read::take(&mut *reader, limit).read_line(&mut line)?;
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
                // The daemon may have ended the question and sent its reply while the person was
                // answering: a lost answer is not an error, and the reply is read next.
                let _ = writer.write_all(&encode_line(&Answer { approve })?);
            }
            ServerMessage::Waiting { peer_name } => prompts.waiting(&peer_name),
            ServerMessage::File { item, size } => {
                let sink = sink
                    .take()
                    .ok_or_else(|| CoreError::Invalid("unexpected file from scripd".into()))?;
                let out = sink.begin(&item, size)?;
                let copied = std::io::copy(&mut Read::take(&mut *reader, size), out)?;
                out.flush()?;
                if copied != size {
                    return Err(CoreError::Invalid(
                        "scripd stopped sending the file part way".into(),
                    ));
                }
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
            ServerMessage::Waiting {
                peer_name: "phone".into(),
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

    #[tokio::test]
    async fn bodies_round_trip_and_truncation_is_detected() -> Result<()> {
        let data: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        let mut wire = Vec::new();
        write_body(&mut wire, &mut &data[..]).map_err(|e| CoreError::Invalid(format!("{e:?}")))?;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
        pump_body(&mut &wire[..], tx).await;
        let mut back = Vec::new();
        while let Some(chunk) = rx.recv().await {
            back.extend_from_slice(&chunk?);
        }
        assert_eq!(back, data);

        // Cut before the terminator: the receiver gets an error, not a short file.
        let cut = &wire[..wire.len() - 4];
        let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
        pump_body(&mut &cut[..], tx).await;
        let mut saw_error = false;
        while let Some(chunk) = rx.recv().await {
            saw_error |= chunk.is_err();
        }
        assert!(saw_error);

        // An oversized frame is refused before allocating it.
        let mut hostile = u32::MAX.to_be_bytes().to_vec();
        hostile.extend_from_slice(b"xx");
        assert!(read_frame(&mut &hostile[..]).await.is_err());
        Ok(())
    }

    #[test]
    fn a_cancelled_call_returns_and_hangs_up() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scrip.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        let cancel = Arc::new(Cancel::default());
        let caller = std::thread::spawn({
            let (path, cancel) = (path.clone(), cancel.clone());
            move || call_cancellable(&path, &Request::Invite, &mut NoClientPrompts, &cancel)
        });
        // A daemon that reads the request and then never answers.
        let (server, _) = listener.accept()?;
        let mut line = String::new();
        BufReader::new(server.try_clone()?).read_line(&mut line)?;
        assert!(line.contains("invite"));
        cancel.cancel();
        let result = caller
            .join()
            .map_err(|_| CoreError::Invalid("caller panicked".into()))?;
        assert!(matches!(result, Err(CoreError::Invalid(m)) if m == "cancelled"));
        // The daemon sees the client leave.
        let mut rest = Vec::new();
        assert_eq!((&server).read_to_end(&mut rest)?, 0);

        // A handle cancelled up front never connects.
        let early = Cancel::default();
        early.cancel();
        let result = call_cancellable(&path, &Request::Status, &mut NoClientPrompts, &early);
        assert!(matches!(result, Err(CoreError::Invalid(m)) if m == "cancelled"));
        Ok(())
    }

    #[test]
    fn a_silent_daemon_times_out_as_not_answering() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scrip.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        let server = std::thread::spawn(move || {
            // Accepts and reads the request, then stays silent until the client gives up.
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let _ = reader.read_line(&mut line);
            }
        });
        let started = std::time::Instant::now();
        let result = call_with_timeout(&path, &Request::Status, Duration::from_millis(200));
        assert!(
            matches!(&result, Err(CoreError::Invalid(m)) if m.starts_with(NO_ANSWER)),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = server.join();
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
