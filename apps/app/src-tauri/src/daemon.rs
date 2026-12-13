//! Starting `scripd` when the app finds none running.
//!
//! `scripd` stays the one owner of this device's data, so the app never opens the database
//! itself. When nothing answers on the socket, the app starts `scripd` (found next to the app's
//! own executable, else on `PATH`) as a detached process that keeps running after the window
//! closes, exactly as if the person had started it. If no `scripd` can be found or it exits at
//! once, the frontend shows the reason and how to start it by hand.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::{CommandError, CommandResult};

/// How long a freshly started `scripd` may take to open its socket.
const START_TIMEOUT: Duration = Duration::from_secs(15);

/// What the app knows about the `scripd` it started.
#[derive(Debug, Default)]
pub struct Launcher {
    /// Overrides the search (tests, packaging).
    pub program: Option<PathBuf>,
    started: Mutex<Option<Child>>,
}

impl Launcher {
    pub fn with_program(program: PathBuf) -> Self {
        Self {
            program: Some(program),
            started: Mutex::new(None),
        }
    }

    /// Starts `scripd` for `socket` unless something already answers there, then waits until
    /// it does. Returns whether a daemon was started.
    pub fn ensure(&self, socket: &Path) -> CommandResult<bool> {
        if answers(socket) {
            return Ok(false);
        }
        let mut started = self.started.lock().unwrap_or_else(|e| e.into_inner());
        // Another caller may have started it while this one waited for the lock.
        if answers(socket) {
            return Ok(false);
        }
        // A daemon this app started earlier and that is still alive is just slow: wait on it.
        let alive = match started.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        };
        if !alive {
            let program = self.program.clone().or_else(find_scripd).ok_or_else(|| {
                CommandError::unreachable(
                    "scripd is not running and was not found next to the app or on PATH. \
                         Install it with `cargo install --locked --path apps/cli`, then start \
                         it with `scripd` or `systemctl --user start scripd`.",
                )
            })?;
            if !program.is_absolute() {
                return Err(CommandError::unreachable(format!(
                    "refusing to start scripd from a relative path ({})",
                    program.display()
                )));
            }
            *started = Some(spawn(&program, socket)?);
        }
        let start = Instant::now();
        loop {
            if answers(socket) {
                return Ok(true);
            }
            if let Some(child) = started.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                *started = None;
                return Err(CommandError::unreachable(format!(
                    "scripd stopped right after starting ({status}). Run `scripd` in a \
                     terminal to see why."
                )));
            }
            if start.elapsed() > START_TIMEOUT {
                return Err(CommandError::unreachable(
                    "scripd was started but did not open its socket in time. Run `scripd` in a \
                     terminal to see why.",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Whether a daemon accepts connections on `socket`.
pub fn answers(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// `scripd` next to this executable (an installed bundle), else the first on `PATH`.
pub fn find_scripd() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let path = std::env::var_os("PATH");
    candidates(exe.as_deref(), path.as_deref())
        .into_iter()
        .find(|p| is_executable(p))
}

/// Where to look for `scripd`, in order, absolute paths only: a relative `PATH` entry (such as
/// `.` or an empty one) would make the app run whatever `scripd` sits in its working directory.
pub fn candidates(exe: Option<&Path>, path: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    let beside = exe.and_then(Path::parent).map(|dir| dir.join("scripd"));
    let on_path = path
        .map(|p| std::env::split_paths(p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|dir| dir.join("scripd"));
    beside
        .into_iter()
        .chain(on_path)
        .filter(|p| p.is_absolute())
        .collect()
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Starts `scripd` in its own process group, so it outlives the app and a terminal's Ctrl-C.
fn spawn(program: &Path, socket: &Path) -> CommandResult<Child> {
    use std::os::unix::process::CommandExt;
    Command::new(program)
        .arg("--socket")
        .arg(socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| {
            CommandError::unreachable(format!("starting {} failed: {e}", program.display()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    #[test]
    fn a_missing_program_is_reported_not_retried_forever() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let launcher = Launcher::with_program(dir.path().join("no-such-scripd"));
        let err = launcher
            .ensure(&dir.path().join("scrip.sock"))
            .err()
            .ok_or("expected an error")?;
        assert_eq!(err.kind, ErrorKind::Unreachable);
        assert!(err.message.contains("starting"), "{}", err.message);
        Ok(())
    }

    #[test]
    fn a_daemon_that_exits_at_once_is_reported() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let launcher = Launcher::with_program(PathBuf::from("/bin/false"));
        let err = launcher
            .ensure(&dir.path().join("scrip.sock"))
            .err()
            .ok_or("expected an error")?;
        assert_eq!(err.kind, ErrorKind::Unreachable);
        assert!(
            err.message.contains("stopped right after starting"),
            "{}",
            err.message
        );
        Ok(())
    }

    #[test]
    fn only_absolute_places_are_searched() {
        let found = candidates(
            Some(Path::new("/opt/scrip/scrip-app")),
            Some(std::ffi::OsStr::new(".:bin::/usr/local/bin:/usr/bin")),
        );
        assert_eq!(
            found,
            vec![
                PathBuf::from("/opt/scrip/scripd"),
                PathBuf::from("/usr/local/bin/scripd"),
                PathBuf::from("/usr/bin/scripd"),
            ]
        );
        assert!(candidates(Some(Path::new("scrip-app")), None).is_empty());
    }

    #[test]
    fn a_listening_socket_needs_no_daemon() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let socket = dir.path().join("scrip.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket)?;
        let launcher = Launcher::with_program(dir.path().join("never-run"));
        assert!(!launcher.ensure(&socket)?);
        Ok(())
    }
}
