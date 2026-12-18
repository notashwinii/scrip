//! Where requests go: the local `scripd` over its socket (Linux desktop), or a [`Service`] in
//! this process (mobile, where no daemon exists, and tests). The commands in
//! [`crate::commands`] are written once against [`Backend`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use scrip_core::files::{MAX_FILE_SIZE, OutputFile, format_size};
use scrip_core::service::{NoPrompts, Request, Response, Service};
use scrip_core::{CoreError, Item};
use tokio::sync::watch;

#[cfg(all(unix, desktop))]
use crate::daemon::Launcher;
use crate::error::{CommandError, CommandResult};
use crate::pairing::{PairingSession, SessionPrompter};

pub enum Backend {
    /// A `scripd` listening on `path`; `launcher` starts one when none answers.
    #[cfg(all(unix, desktop))]
    Socket {
        path: PathBuf,
        launcher: Arc<Launcher>,
    },
    /// The service itself, owned by this process (possibly still starting).
    InProcess(ServiceHandle),
}

/// A [`Service`] owned by this process that may still be starting: requests made meanwhile
/// wait for it, and fail with the reason if it could not start.
#[derive(Clone)]
pub struct ServiceHandle(watch::Receiver<Option<Result<Arc<Service>, String>>>);

/// Completes a [`ServiceHandle`] created by [`ServiceHandle::starting`].
pub struct ServiceStarter(watch::Sender<Option<Result<Arc<Service>, String>>>);

impl ServiceHandle {
    /// A service that is already running.
    pub fn ready(service: Arc<Service>) -> Self {
        let (_, rx) = watch::channel(Some(Ok(service)));
        Self(rx)
    }

    /// A service that is starting: [`ServiceStarter::finish`] hands it over (or why not).
    pub fn starting() -> (Self, ServiceStarter) {
        let (tx, rx) = watch::channel(None);
        (Self(rx), ServiceStarter(tx))
    }

    /// The service, once it has started.
    pub async fn get(&self) -> CommandResult<Arc<Service>> {
        let mut rx = self.0.clone();
        let started = rx
            .wait_for(Option::is_some)
            .await
            .map_err(|_| CommandError::unreachable("Scrip stopped before it finished starting"))?;
        match started.as_ref() {
            Some(Ok(service)) => Ok(service.clone()),
            Some(Err(why)) => Err(CommandError::unreachable(format!(
                "Scrip could not start: {why}"
            ))),
            None => Err(CommandError::unreachable("Scrip is still starting")),
        }
    }

    /// The service if it is running now (never waits).
    pub fn now(&self) -> Option<Arc<Service>> {
        match self.0.borrow().as_ref() {
            Some(Ok(service)) => Some(service.clone()),
            _ => None,
        }
    }
}

impl ServiceStarter {
    pub fn finish(self, started: Result<Arc<Service>, String>) {
        // Nobody listening just means the app is closing.
        let _ = self.0.send(Some(started));
    }
}

/// Async stream of file bytes (e.g. from a background Android content-resolver pipe).
pub type ByteStream =
    std::pin::Pin<Box<dyn futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Send>>;

/// Bytes for a new file item: an open file (or descriptor), bytes in memory, or a byte stream.
pub enum FileSource {
    File(std::fs::File),
    Bytes(Vec<u8>),
    Stream(ByteStream),
}

impl Backend {
    #[cfg(all(unix, desktop))]
    pub fn socket(path: PathBuf, launcher: Launcher) -> Self {
        Self::Socket {
            path,
            launcher: Arc::new(launcher),
        }
    }

    /// A service already running in this process.
    pub fn in_process(service: Arc<Service>) -> Self {
        Self::InProcess(ServiceHandle::ready(service))
    }

    /// Makes sure something will answer requests, starting `scripd` if needed. Returns whether
    /// a daemon was started.
    pub async fn connect(&self) -> CommandResult<bool> {
        match self {
            #[cfg(all(unix, desktop))]
            Self::Socket { path, launcher } => {
                let (path, launcher) = (path.clone(), launcher.clone());
                tokio::task::spawn_blocking(move || launcher.ensure(&path)).await?
            }
            Self::InProcess(handle) => {
                handle.get().await?;
                Ok(false)
            }
        }
    }

    /// One request that needs no person.
    pub async fn call(&self, request: Request) -> CommandResult<Response> {
        match self {
            #[cfg(all(unix, desktop))]
            Self::Socket { path, .. } => {
                let path = path.clone();
                let idle = answer_within(&request);
                let response = tokio::task::spawn_blocking(move || {
                    scrip_core::service::ipc::call_with_timeout(&path, &request, idle)
                })
                .await??;
                Ok(response)
            }
            Self::InProcess(handle) => {
                Ok(handle.get().await?.handle(request, &mut NoPrompts).await?)
            }
        }
    }

    /// A pairing request (invite or join): its questions go through `session`, and cancelling
    /// the session abandons it.
    pub async fn call_pairing(
        &self,
        request: Request,
        session: Arc<PairingSession>,
    ) -> CommandResult<Response> {
        match self {
            #[cfg(all(unix, desktop))]
            Self::Socket { path, .. } => {
                let path = path.clone();
                let runtime = tokio::runtime::Handle::current();
                let response = tokio::task::spawn_blocking(move || {
                    let mut prompts = crate::pairing::BlockingPrompts {
                        session: session.clone(),
                        runtime,
                    };
                    scrip_core::service::ipc::call_cancellable(
                        &path,
                        &request,
                        &mut prompts,
                        session.socket_cancel(),
                    )
                })
                .await??;
                Ok(response)
            }
            Self::InProcess(handle) => {
                let service = handle.get().await?;
                let token = session.cancelled().clone();
                let mut prompter = SessionPrompter(session);
                tokio::select! {
                    response = service.handle(request, &mut prompter) => Ok(response?),
                    () = token.cancelled() => Err(CommandError::cancelled()),
                }
            }
        }
    }

    /// Writes file item `id` to exactly `target` (the person chose it in a save dialog, which
    /// already asked before replacing a file). The bytes go to a temporary file beside it
    /// first, so a failed download never leaves a partial file under the real name.
    pub async fn save_file(&self, id: &str, target: &Path) -> CommandResult<(Item, PathBuf)> {
        let (dir, name) = split_target(target)?;
        match self {
            #[cfg(all(unix, desktop))]
            Self::Socket { path, .. } => {
                let (path, id) = (path.clone(), id.to_owned());
                let saved = tokio::task::spawn_blocking(move || {
                    let mut sink = TargetSink {
                        dir,
                        name,
                        output: None,
                    };
                    let item = scrip_core::service::ipc::read_file(&path, &id, &mut sink)?;
                    let output = sink
                        .output
                        .ok_or_else(|| CoreError::Invalid("scripd sent no file".into()))?;
                    Ok::<_, CoreError>((item, output.commit(true)?))
                })
                .await??;
                Ok(saved)
            }
            Self::InProcess(handle) => {
                let service = handle.get().await?;
                let (item, blob, mut reader) = service.open_file(id).await?;
                let mut output = OutputFile::create(&dir, &name)?;
                let mut out = tokio::fs::File::from_std(output.file()?.try_clone()?);
                let copied = tokio::io::copy(&mut reader, &mut out).await?;
                if copied != blob.size {
                    return Err(CommandError::failed("the stored file is incomplete"));
                }
                tokio::io::AsyncWriteExt::flush(&mut out).await?;
                drop(out);
                let path = tokio::task::spawn_blocking(move || output.commit(true)).await??;
                Ok((item, path))
            }
        }
    }

    /// Reads an image file item's bytes into memory for the clipboard, when they are on this
    /// device. Only the in-process service has this: the phone's copy-on-open setting looks at
    /// the feed first and never waits for a download, so a missing blob is refused rather than
    /// fetched here.
    pub async fn read_image_bytes(&self, id: &str) -> CommandResult<Vec<u8>> {
        use tokio::io::AsyncReadExt;
        let cap = scrip_core::clipboard::MAX_IMAGE_BYTES;
        match self {
            #[cfg(all(unix, desktop))]
            Self::Socket { .. } => Err(CommandError::failed(
                "reading an image into memory needs the in-process service",
            )),
            Self::InProcess(handle) => {
                let service = handle.get().await?;
                let (_, blob, mut reader) = service.open_file(id).await?;
                if blob.size > cap {
                    return Err(CommandError::failed(format!(
                        "the image is larger than {} MiB",
                        cap / (1024 * 1024)
                    )));
                }
                let mut bytes = Vec::new();
                (&mut reader).take(cap + 1).read_to_end(&mut bytes).await?;
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > cap {
                    return Err(CommandError::failed(
                        "the stored image is larger than it says",
                    ));
                }
                if bytes.len() as u64 != blob.size {
                    return Err(CommandError::failed("the stored image is incomplete"));
                }
                Ok(bytes)
            }
        }
    }

    /// Writes file item `id` into `out`, an already open destination (a document the person
    /// created through the system's file picker, which hands over a descriptor rather than a
    /// path). Only the in-process service writes this way. Returns the bytes written.
    pub async fn write_file_into(&self, id: &str, out: std::fs::File) -> CommandResult<u64> {
        match self {
            #[cfg(all(unix, desktop))]
            Self::Socket { .. } => Err(CommandError::failed(
                "saving into an open document needs the in-process service",
            )),
            Self::InProcess(handle) => {
                let service = handle.get().await?;
                let (_, blob, mut reader) = service.open_file(id).await?;
                // A provider may hand over a pipe rather than a file, which cannot be synced.
                let regular = out.metadata().is_ok_and(|m| m.is_file());
                let mut out = tokio::fs::File::from_std(out);
                let copied = tokio::io::copy(&mut reader, &mut out).await?;
                tokio::io::AsyncWriteExt::flush(&mut out).await?;
                if regular {
                    out.sync_all().await?;
                }
                if copied != blob.size {
                    return Err(CommandError::failed("the stored file is incomplete"));
                }
                Ok(copied)
            }
        }
    }

    /// Adds the file at `source` (a regular file of at most [`MAX_FILE_SIZE`]).
    ///
    /// The file is opened without following a symlink, and only the handle that was opened is
    /// checked: a path that is a symlink — or one swapped for a symlink after it was listed —
    /// is refused instead of read.
    pub async fn add_file(&self, source: &Path) -> CommandResult<Item> {
        let name = source
            .file_name()
            .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
        self.add_file_as(source, &name).await
    }

    /// Adds the regular file at `source` under the item name `name`.
    pub async fn add_file_as(&self, source: &Path, name: &str) -> CommandResult<Item> {
        let shown = source.display().to_string();
        let file = open_regular_file(source)?;
        let meta = file.metadata().map_err(CoreError::from)?;
        check_size(&shown, meta.len())?;
        self.add_stream(name, FileSource::File(file)).await
    }

    /// Adds a file item named `name` with the bytes of `source`, streamed (never read into
    /// memory whole). A source of known size over [`MAX_FILE_SIZE`] is refused before any byte
    /// moves; the service also enforces the limit while streaming, for sources such as pipes
    /// whose size is not known.
    pub async fn add_stream(&self, name: &str, source: FileSource) -> CommandResult<Item> {
        if let FileSource::File(file) = &source
            && let Ok(meta) = file.metadata()
            && meta.is_file()
        {
            check_size(name, meta.len())?;
        }
        match self {
            #[cfg(all(unix, desktop))]
            Self::Socket { path, .. } => {
                if matches!(source, FileSource::Stream(_)) {
                    return Err(CommandError::failed(
                        "streaming sources need the in-process service",
                    ));
                }
                let (path, name) = (path.clone(), name.to_owned());
                let response = tokio::task::spawn_blocking(move || {
                    let mut reader: Box<dyn std::io::Read + Send> = match source {
                        FileSource::File(file) => Box::new(file),
                        FileSource::Bytes(bytes) => Box::new(std::io::Cursor::new(bytes)),
                        FileSource::Stream(_) => {
                            return Err(CoreError::Invalid(
                                "streaming sources need the in-process service".into(),
                            ));
                        }
                    };
                    scrip_core::service::ipc::send_file(&path, &name, &mut reader)
                })
                .await??;
                match response {
                    Response::Item { item } => Ok(item),
                    _ => Err(CommandError::failed("unexpected reply from scripd")),
                }
            }
            Self::InProcess(handle) => {
                let service = handle.get().await?;
                let item = match source {
                    FileSource::File(file) => {
                        let stream =
                            tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));
                        service.add_file(name, stream).await?
                    }
                    FileSource::Bytes(bytes) => {
                        let chunk: std::io::Result<bytes::Bytes> = Ok(bytes.into());
                        service
                            .add_file(name, futures_util::stream::iter([chunk]))
                            .await?
                    }
                    FileSource::Stream(stream) => service.add_file(name, stream).await?,
                };
                Ok(item)
            }
        }
    }
}

fn check_size(shown: &str, len: u64) -> CommandResult<()> {
    if len > MAX_FILE_SIZE {
        return Err(CommandError::failed(format!(
            "{shown} is larger than the {} limit",
            format_size(MAX_FILE_SIZE)
        )));
    }
    Ok(())
}

/// Opens `path` for reading, without following a symlink, and returns it only if the handle
/// that was opened is a regular file.
///
/// A path that is a symlink, or one swapped for a symlink between being listed and being
/// opened, is refused instead of read: `O_NOFOLLOW` makes the open itself fail. The check then
/// looks at the opened handle's metadata, not at the path again, so nothing can change under it.
pub(crate) fn open_regular_file(path: &Path) -> CommandResult<std::fs::File> {
    let shown = path.display().to_string();
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|e| CommandError::failed(format!("cannot open {shown}: {e}")))?;
    let meta = file.metadata().map_err(CoreError::from)?;
    if !meta.is_file() {
        return Err(CommandError::failed(format!(
            "{shown} is not a regular file"
        )));
    }
    Ok(file)
}

/// How long scripd may stay silent on a request before the app treats it as gone. A sync
/// waits on other devices, so it gets longer.
pub fn answer_within(request: &Request) -> Duration {
    match request {
        Request::Sync => SYNC_ANSWER,
        _ => ANSWER,
    }
}

/// Requests that need no person must be answered within this long.
pub const ANSWER: Duration = Duration::from_secs(15);
/// A sync waits on every other device.
pub const SYNC_ANSWER: Duration = Duration::from_secs(180);

/// The directory and file name of a save target.
fn split_target(target: &Path) -> CommandResult<(PathBuf, String)> {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| CommandError::failed("choose a file name to save to"))?;
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| CommandError::failed("choose a folder to save into"))?;
    Ok((dir.to_owned(), name))
}

/// Receives a file from `scripd` into a temporary file beside the chosen target.
#[cfg(all(unix, desktop))]
struct TargetSink {
    dir: PathBuf,
    name: String,
    output: Option<OutputFile>,
}

#[cfg(all(unix, desktop))]
impl scrip_core::service::ipc::FileSink for TargetSink {
    fn begin(&mut self, _item: &Item, _size: u64) -> scrip_core::Result<&mut dyn std::io::Write> {
        let output = self
            .output
            .insert(OutputFile::create(&self.dir, &self.name)?);
        Ok(output.file()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sync_may_take_longer_than_other_requests() {
        assert_eq!(answer_within(&Request::Status), ANSWER);
        assert_eq!(answer_within(&Request::Sync), SYNC_ANSWER);
    }

    #[test]
    fn save_targets_split_into_folder_and_name() -> CommandResult<()> {
        let (dir, name) = split_target(Path::new("/home/me/Downloads/report.pdf"))?;
        assert_eq!(dir, Path::new("/home/me/Downloads"));
        assert_eq!(name, "report.pdf");
        assert!(split_target(Path::new("/")).is_err());
        assert!(split_target(Path::new("report.pdf")).is_err());
        Ok(())
    }

    #[test]
    fn oversized_files_are_refused_by_name() {
        assert!(check_size("a", MAX_FILE_SIZE).is_ok());
        let err = check_size("big.iso", MAX_FILE_SIZE + 1).err();
        assert!(err.is_some_and(|e| e.message.contains("big.iso")));
    }

    #[cfg(unix)]
    #[test]
    fn opened_files_are_regular_and_never_symlinks() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, b"hi")?;
        assert!(open_regular_file(&file).is_ok());
        // A symlink, a directory and a missing path are all refused.
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&file, &link)?;
        assert!(open_regular_file(&link).is_err());
        assert!(open_regular_file(dir.path()).is_err());
        assert!(open_regular_file(&dir.path().join("missing")).is_err());
        // Swapping a link in after it was a plain file still does not read it.
        let swapped = dir.path().join("swapped.txt");
        std::fs::write(&swapped, b"first")?;
        assert!(open_regular_file(&swapped).is_ok());
        std::fs::remove_file(&swapped)?;
        std::os::unix::fs::symlink(&file, &swapped)?;
        assert!(open_regular_file(&swapped).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_service_that_failed_to_start_is_reported_as_unreachable() {
        let (handle, starter) = ServiceHandle::starting();
        assert!(handle.now().is_none());
        let waiting = tokio::spawn({
            let handle = handle.clone();
            async move { handle.get().await }
        });
        starter.finish(Err("disk full".into()));
        let err = waiting.await.ok().and_then(Result::err);
        let err = err.map(|e| (e.kind, e.message));
        assert_eq!(
            err,
            Some((
                crate::error::ErrorKind::Unreachable,
                "Scrip could not start: disk full".into()
            ))
        );
    }

    #[tokio::test]
    async fn a_starter_dropped_unfinished_is_reported() {
        let (handle, starter) = ServiceHandle::starting();
        drop(starter);
        let err = handle.get().await.err();
        assert!(err.is_some_and(|e| e.kind == crate::error::ErrorKind::Unreachable));
    }
}
