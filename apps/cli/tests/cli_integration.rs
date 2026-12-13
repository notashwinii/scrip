//! End to end through the real binaries: two `scripd` daemons on loopback (no relays), driven
//! by `scrip` exactly as a person would.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Daemon {
    child: Child,
    socket: PathBuf,
    data: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_scripd(data: &Path, socket: &Path, name: &str) -> std::io::Result<Child> {
    Command::new(env!("CARGO_BIN_EXE_scripd"))
        .arg("--data-dir")
        .arg(data)
        .arg("--socket")
        .arg(socket)
        .args(["--name", name, "--offline", "--bind", "127.0.0.1:0"])
        .args(["--sync-interval", "3600"])
        .env_remove("SCRIP_DATA_DIR")
        .env_remove("SCRIP_SOCKET")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn daemon(name: &str) -> Result<Daemon, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let socket = dir.path().join("run/scrip.sock");
    let child = spawn_scripd(&data, &socket, name)?;
    let d = Daemon {
        child,
        socket,
        data,
        _dir: dir,
    };
    let start = Instant::now();
    while !d.socket.exists() {
        if start.elapsed() > Duration::from_secs(30) {
            return Err("scripd did not start".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(d)
}

fn scrip_cmd(d: &Daemon, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_scrip"));
    cmd.arg("--socket").arg(&d.socket).args(args);
    cmd.env_remove("SCRIP_SOCKET");
    cmd
}

fn scrip_with_input(d: &Daemon, args: &[&str], input: &str) -> std::io::Result<Output> {
    let mut child = scrip_cmd(d, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes())?;
    }
    child.wait_with_output()
}

/// Runs `scrip`, requiring success; returns stdout.
fn scrip(d: &Daemon, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = scrip_with_input(d, args, "")?;
    if !out.status.success() {
        return Err(format!(
            "scrip {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

fn scrip_json(d: &Daemon, args: &[&str]) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    Ok(serde_json::from_str(&scrip(d, &all)?)?)
}

/// `scrip invite` on `inviter`, `scrip join` on `joiner`; each answers its code prompt.
fn pair(
    inviter: &Daemon,
    joiner: &Daemon,
    inviter_answer: &str,
) -> Result<(Output, Output), Box<dyn std::error::Error>> {
    let mut invite = scrip_cmd(inviter, &["invite"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // The answer waits in the pipe until the prompt reads it.
    if let Some(stdin) = invite.stdin.as_mut() {
        stdin.write_all(inviter_answer.as_bytes())?;
    }
    let mut stdout = BufReader::new(invite.stdout.take().ok_or("no stdout")?);
    let mut ticket = String::new();
    stdout.read_line(&mut ticket)?;
    assert!(ticket.starts_with("scrip://pair/"), "got {ticket:?}");
    let join = scrip_with_input(joiner, &["join", ticket.trim()], "y\n")?;
    // Keep reading so the invite can print its outcome.
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest)?;
    let invite = invite.wait_with_output()?;
    Ok((invite, join))
}

fn texts(list: &serde_json::Value) -> Vec<String> {
    list["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|i| {
                    i["content"]["inline_text"]
                        .as_str()
                        .or_else(|| i["content"]["raw_url"].as_str())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn two_devices_pair_share_burn_and_edit_the_pad() -> TestResult {
    let laptop = daemon("laptop")?;
    let phone = daemon("phone")?;
    assert!(scrip(&laptop, &["status"])?.contains("not paired yet"));

    let (invite, join) = pair(&laptop, &phone, "y\n")?;
    assert!(
        invite.status.success(),
        "{}",
        String::from_utf8_lossy(&invite.stderr)
    );
    assert!(
        join.status.success(),
        "{}",
        String::from_utf8_lossy(&join.stderr)
    );
    let devices = scrip(&laptop, &["devices"])?;
    assert!(devices.contains("laptop  (this device)") && devices.contains("phone"));

    // A clip and a link from the phone, piped in and passed as arguments.
    let added = scrip_with_input(&phone, &["add"], "from the phone")?;
    assert!(added.status.success());
    scrip(&phone, &["add", "https://example.com/page"])?;
    assert!(scrip(&phone, &["sync"])?.contains("laptop: synced"));
    let list = scrip_json(&laptop, &["list"])?;
    assert_eq!(texts(&list), ["https://example.com/page", "from the phone"]);
    assert_eq!(scrip(&laptop, &["paste"])?, "https://example.com/page");

    // Burn on the laptop by the short reference `list` shows; it is gone on the phone too.
    let id = list["items"][1]["id"].as_str().ok_or("no id")?.to_owned();
    let reference = &id[id.len() - 8..];
    assert_eq!(scrip(&laptop, &["get", reference])?, "from the phone");
    scrip(&laptop, &["burn", reference])?;
    scrip(&laptop, &["sync"])?;
    assert_eq!(
        texts(&scrip_json(&phone, &["list"])?),
        ["https://example.com/page"]
    );
    assert!(scrip(&phone, &["get", &id]).is_err());

    // The scratchpad is shared too.
    scrip(&laptop, &["pad", "shopping:", "milk"])?;
    scrip(&laptop, &["sync"])?;
    assert_eq!(scrip(&phone, &["pad"])?, "shopping: milk");
    Ok(())
}

#[test]
fn a_declined_invite_admits_nobody() -> TestResult {
    let laptop = daemon("laptop")?;
    let stranger = daemon("stranger")?;
    let (invite, join) = pair(&laptop, &stranger, "n\n")?;
    assert!(!invite.status.success());
    assert!(!join.status.success());
    assert!(scrip(&stranger, &["status"])?.contains("not paired yet"));
    assert!(!scrip(&laptop, &["devices"])?.contains("stranger"));
    Ok(())
}

#[test]
fn the_daemon_is_private_and_sole_owner_of_its_data() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let d = daemon("solo")?;
    let mode = std::fs::metadata(&d.socket)?.permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "socket is owner-only");

    // A second daemon on the same data directory refuses to start.
    let other_socket = d.socket.with_file_name("other.sock");
    let out = spawn_scripd(&d.data, &other_socket, "twin")?.wait_with_output()?;
    assert!(!out.status.success());
    assert!(!other_socket.exists());

    // So does one on the same socket.
    let fresh = tempfile::tempdir()?;
    let out = spawn_scripd(&fresh.path().join("data"), &d.socket, "twin")?.wait_with_output()?;
    assert!(!out.status.success());

    // Without a daemon, the CLI says how to fix it.
    let missing = Command::new(env!("CARGO_BIN_EXE_scrip"))
        .arg("--socket")
        .arg(fresh.path().join("none.sock"))
        .arg("status")
        .output()?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("is it running?"));

    // Bad input is refused with a message, not a crash.
    let empty = scrip_with_input(&d, &["add"], "  \n")?;
    assert!(!empty.status.success());
    assert!(scrip(&d, &["get", "zz"]).is_err());
    assert!(scrip(&d, &["join", "scrip://pair/garbage"]).is_err());
    Ok(())
}

/// An invite works only while its `scrip invite` runs: once cancelled, it admits nobody.
#[test]
fn a_cancelled_invite_cannot_be_used_later() -> TestResult {
    let laptop = daemon("laptop")?;
    let phone = daemon("phone")?;
    let mut invite = scrip_cmd(&laptop, &["invite"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = BufReader::new(invite.stdout.take().ok_or("no stdout")?);
    let mut ticket = String::new();
    stdout.read_line(&mut ticket)?;
    // The person gives up (Ctrl-C).
    invite.kill()?;
    invite.wait()?;
    std::thread::sleep(Duration::from_millis(300));

    let join = scrip_with_input(&phone, &["join", ticket.trim()], "y\n")?;
    assert!(!join.status.success());
    assert!(scrip(&phone, &["status"])?.contains("not paired yet"));
    assert!(!scrip(&laptop, &["devices"])?.contains("phone"));
    Ok(())
}

#[test]
fn clips_round_trip_exactly_and_print_safely() -> TestResult {
    let d = daemon("solo")?;
    // Piped input is stored as given, trailing newline included, and piped back unchanged.
    let added = scrip_with_input(&d, &["add"], "line one\nline two\n")?;
    assert!(added.status.success());
    assert_eq!(scrip(&d, &["paste"])?, "line one\nline two\n");

    // Escape sequences from a clip never reach the terminal through `list`.
    scrip(&d, &["add", "innocent\u{1b}]0;owned\u{7}\u{1b}[2J"])?;
    let listed = scrip(&d, &["list"])?;
    assert!(
        !listed.contains('\u{1b}') && !listed.contains('\u{7}'),
        "{listed:?}"
    );

    // A page of large clips still fits in one reply.
    let big = "\"quoted\"\n".repeat(3000);
    for _ in 0..30 {
        let out = scrip_with_input(&d, &["add"], &big)?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let list = scrip_json(&d, &["list", "-n", "50"])?;
    assert_eq!(list["items"].as_array().map(Vec::len), Some(32));
    Ok(())
}

/// A second `scrip invite` replaces the first: the first ends, its invite admits nobody, and the
/// new one works.
#[test]
fn a_newer_invite_replaces_the_older_one() -> TestResult {
    let laptop = daemon("laptop")?;
    let phone = daemon("phone")?;
    let start = |d: &Daemon| -> Result<
        (Child, BufReader<std::process::ChildStdout>, String),
        Box<dyn std::error::Error>,
    > {
        let mut child = scrip_cmd(d, &["invite"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(stdin) = child.stdin.as_mut() {
            stdin.write_all(b"y\n")?;
        }
        let mut stdout = BufReader::new(child.stdout.take().ok_or("no stdout")?);
        let mut ticket = String::new();
        stdout.read_line(&mut ticket)?;
        Ok((child, stdout, ticket.trim().to_owned()))
    };
    let (first, _first_out, old_ticket) = start(&laptop)?;
    let (second, mut second_out, new_ticket) = start(&laptop)?;
    let first = first.wait_with_output()?;
    assert!(!first.status.success());
    assert!(String::from_utf8_lossy(&first.stderr).contains("newer invite"));

    let stale = scrip_with_input(&phone, &["join", &old_ticket], "y\n")?;
    assert!(!stale.status.success(), "the replaced invite is dead");
    let fresh = scrip_with_input(&phone, &["join", &new_ticket], "y\n")?;
    assert!(
        fresh.status.success(),
        "{}",
        String::from_utf8_lossy(&fresh.stderr)
    );
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut second_out, &mut rest)?;
    assert!(second.wait_with_output()?.status.success());
    assert!(scrip(&laptop, &["devices"])?.contains("phone"));
    Ok(())
}
