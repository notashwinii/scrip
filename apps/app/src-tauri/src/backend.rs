//! Where requests go: the local `scripd` over its socket (Linux desktop), or a [`Service`] in
//! this process (mobile, where no daemon exists, and tests). The commands in
//! [`crate::commands`] are written once against [`Backend`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use scrip_core::files::{MAX_FILE_SIZE, OutputFile, format_size};
use scrip_core::service::{NoPrompts, Request, Response, Service};
use scrip_core::{CoreError, Item};

use crate::daemon::Launcher;
use crate::error::{CommandError, CommandResult};
use crate::pairing::{PairingSession, SessionPrompter};

pub enum Backend {
    /// A `scripd` listening on `path`; `launcher` starts one when none answers.
    #[cfg(unix)]
    Socket {
        path: PathBuf,
        launcher: Arc<Launcher>,
    },
    /// The service itself, owned by this process.
    InProcess(Arc<Service>),
}

impl Backend {
    #[cfg(unix)]
    pub fn socket(path: PathBuf, launcher: Launcher) -> Self {
        Self::Socket {
            path,
            launcher: Arc::new(launcher),
        }
    }

    /// Makes sure something will answer requests, starting `scripd` if needed. Returns whether
    /// a daemon was started.
    pub async fn connect(&self) -> CommandResult<bool> {
        match self {
            #[cfg(unix)]
            Self::Socket { path, launcher } => {
                let (path, launcher) = (path.clone(), launcher.clone());
                tokio::task::spawn_blocking(move || launcher.ensure(&path)).await?
            }
            Self::InProcess(_) => Ok(false),
        }
    }

    /// One request that needs no person.
    pub async fn call(&self, request: Request) -> CommandResult<Response> {
        match self {
            #[cfg(unix)]
            Self::Socket { path, .. } => {
                let path = path.clone();
                let idle = answer_within(&request);
                let response = tokio::task::spawn_blocking(move || {
                    scrip_core::service::ipc::call_with_timeout(&path, &request, idle)
                })
                .await??;
                Ok(response)
            }
            Self::InProcess(service) => Ok(service.handle(request, &mut NoPrompts).await?),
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
            #[cfg(unix)]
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
            Self::InProcess(service) => {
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
            #[cfg(unix)]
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
            Self::InProcess(service) => {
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

    /// Adds the file at `source` (a regular file of at most [`MAX_FILE_SIZE`]).
    pub async fn add_file(&self, source: &Path) -> CommandResult<Item> {
        let shown = source.display().to_string();
        let file = std::fs::File::open(source)
            .map_err(|e| CommandError::failed(format!("cannot open {shown}: {e}")))?;
        let meta = file.metadata().map_err(CoreError::from)?;
        if !meta.is_file() {
            return Err(CommandError::failed(format!(
                "{shown} is not a regular file"
            )));
        }
        if meta.len() > MAX_FILE_SIZE {
            return Err(CommandError::failed(format!(
                "{shown} is larger than the {} limit",
                format_size(MAX_FILE_SIZE)
            )));
        }
        let name = source
            .file_name()
            .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
        match self {
            #[cfg(unix)]
            Self::Socket { path, .. } => {
                let path = path.clone();
                let response = tokio::task::spawn_blocking(move || {
                    let mut file = file;
                    scrip_core::service::ipc::send_file(&path, &name, &mut file)
                })
                .await??;
                match response {
                    Response::Item { item } => Ok(item),
                    _ => Err(CommandError::failed("unexpected reply from scripd")),
                }
            }
            Self::InProcess(service) => {
                let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));
                Ok(service.add_file(&name, stream).await?)
            }
        }
    }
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
#[cfg(unix)]
struct TargetSink {
    dir: PathBuf,
    name: String,
    output: Option<OutputFile>,
}

#[cfg(unix)]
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
}
