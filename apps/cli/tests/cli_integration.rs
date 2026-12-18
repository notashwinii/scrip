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
        // Tests do not run in a desktop session; the watcher must stay out of the way.
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        // The watcher also looks for a `wayland-N` socket here; the real one must not be found.
        .env("XDG_RUNTIME_DIR", data)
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

impl Daemon {
    /// Stops the daemon, leaving its data in place.
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }

    /// Starts the daemon again on the same data (a device waking up).
    fn restart(&mut self, name: &str) -> TestResult {
        self.stop();
        self.child = spawn_scripd(&self.data, &self.socket, name)?;
        let start = Instant::now();
        while !self.socket.exists() {
            if start.elapsed() > Duration::from_secs(30) {
                return Err("scripd did not restart".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}

/// A Blind Spool on loopback, served by its own runtime for as long as the value lives.
struct SpoolServer {
    url: String,
    _runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

fn spool_server() -> Result<SpoolServer, Box<dyn std::error::Error>> {
    use std::sync::Arc;

    use scrip_spool_server::http::{UPLOAD_GRACE, UploadTracker};
    use scrip_spool_server::{AppState, Store, StoreLimits, router, system_clock};

    let dir = tempfile::tempdir()?;
    let runtime = tokio::runtime::Runtime::new()?;
    let path = dir.path().to_owned();
    let url = runtime.block_on(async move {
        let clock = system_clock();
        let limits = StoreLimits {
            max_mailbox_bytes: 64 * 1024 * 1024,
            max_mailbox_entries: 100,
            max_total_bytes: 256 * 1024 * 1024,
            max_total_entries: 1000,
        };
        let store = Arc::new(Store::open(&path, limits, clock()).await?);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let app = router(AppState {
            store,
            pow_difficulty: 8,
            clock,
            // The audience is the URL's host and its non-default (ephemeral) port.
            audience: listener.local_addr()?.to_string().into(),
            upload_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            uploads_per_mailbox: UploadTracker::default(),
            download_slots: Arc::new(tokio::sync::Semaphore::new(8)),
            downloads_per_mailbox: UploadTracker::default(),
            upload_grace: UPLOAD_GRACE,
        });
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok::<_, Box<dyn std::error::Error>>(url)
    })?;
    Ok(SpoolServer {
        url,
        _runtime: runtime,
        _dir: dir,
    })
}

fn scrip_cmd(d: &Daemon, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_scrip"));
    cmd.arg("--socket").arg(&d.socket).args(args);
    cmd.env_remove("SCRIP_SOCKET").env_remove("SCRIP_GUEST_WEB");
    cmd
}

fn scrip_with_input(d: &Daemon, args: &[&str], input: &str) -> std::io::Result<Output> {
    scrip_with_bytes(d, args, input.as_bytes())
}

fn scrip_with_bytes(d: &Daemon, args: &[&str], input: &[u8]) -> std::io::Result<Output> {
    let mut child = scrip_cmd(d, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    child.wait_with_output()
}

/// Runs `scrip`, requiring success; returns raw stdout.
fn scrip_bytes(d: &Daemon, args: &[&str]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let out = scrip_with_bytes(d, args, b"")?;
    if !out.status.success() {
        return Err(format!(
            "scrip {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out.stdout)
}

/// Bytes that are not UTF-8 and span many socket frames.
fn binary_sample(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 31 + i / 997) % 256).unwrap_or(0))
        .collect()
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

/// `scrip start` reads the daemon's state and prints what is set up and what to do next.
#[test]
fn start_checklist_reports_state_and_the_next_steps() -> TestResult {
    let d = daemon("solo")?;
    let text = scrip(&d, &["start"])?;
    assert!(text.contains("✓ scripd is running"), "{text}");
    assert!(text.contains("✗ No other devices yet"), "{text}");
    assert!(
        text.contains("run `scrip invite` on this device, then scan the QR code with your phone"),
        "{text}"
    );
    assert!(
        text.contains("– No spool (optional: delivers to offline devices)"),
        "{text}"
    );
    assert!(text.contains("`scrip spool set <URL>`"), "{text}");
    #[cfg(target_os = "linux")]
    assert!(
        text.contains("✗ Clipboard sync is off → `scrip clipboard on`"),
        "{text}"
    );

    let json = scrip_json(&d, &["start"])?;
    assert_eq!(json["reachable"], true);
    let checks = json["checks"].as_array().ok_or("checks")?;
    assert_eq!(checks.len(), 4);
    assert_eq!(checks[0]["id"], "daemon");
    assert_eq!(checks[0]["state"], "done");
    assert_eq!(checks[1]["id"], "devices");
    assert_eq!(checks[1]["state"], "missing");
    assert_eq!(checks[2]["id"], "clipboard");
    assert_eq!(checks[3]["id"], "spool");
    assert_eq!(checks[3]["state"], "optional");
    assert!(json.get("error").is_none());
    Ok(())
}

/// Without a daemon the checklist explains how to start one and still exits successfully.
#[test]
fn start_without_a_daemon_says_how_to_start_it() -> TestResult {
    let dir = tempfile::tempdir()?;
    let socket = dir.path().join("none.sock");
    let out = Command::new(env!("CARGO_BIN_EXE_scrip"))
        .arg("--socket")
        .arg(&socket)
        .arg("start")
        .output()?;
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains("✗ scripd is not running"), "{text}");
    assert!(text.contains("`scripd`"), "{text}");
    assert!(
        text.contains("systemctl --user enable --now scripd"),
        "{text}"
    );

    let out = Command::new(env!("CARGO_BIN_EXE_scrip"))
        .arg("--socket")
        .arg(&socket)
        .args(["--json", "start"])
        .output()?;
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(json["reachable"], false);
    assert!(
        json["error"]
            .as_str()
            .is_some_and(|e| e.contains("cannot reach scripd"))
    );
    assert_eq!(json["checks"][0]["state"], "missing");
    Ok(())
}

/// Both the help page and running `scrip` with no arguments point at `scrip start`.
#[test]
fn help_points_at_start_for_first_time_setup() -> TestResult {
    let out = Command::new(env!("CARGO_BIN_EXE_scrip"))
        .arg("--help")
        .output()?;
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains("scrip start"), "{text}");

    let out = Command::new(env!("CARGO_BIN_EXE_scrip")).output()?;
    assert!(!out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("scrip start"), "{text}");
    Ok(())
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
    let start = scrip(&laptop, &["start"])?;
    assert!(start.contains("✓ Paired with 1 other device"), "{start}");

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

#[test]
fn a_dropped_file_is_grabbed_byte_identical_on_another_device() -> TestResult {
    let laptop = daemon("laptop")?;
    let phone = daemon("phone")?;
    let (invite, join) = pair(&laptop, &phone, "y\n")?;
    assert!(invite.status.success() && join.status.success());

    let work = tempfile::tempdir()?;
    let data = binary_sample(1_500_000);
    let source = work.path().join("scan.pdf");
    std::fs::write(&source, &data)?;
    let added = scrip(&laptop, &["drop", source.to_str().ok_or("path")?])?;
    assert!(
        added.starts_with("added ") && added.contains("scan.pdf (1.4 MiB)"),
        "{added}"
    );
    let listed = scrip(&laptop, &["list"])?;
    assert!(
        listed.contains("file") && listed.contains("scan.pdf (1.4 MiB)"),
        "{listed}"
    );
    // Only regular files can be dropped.
    assert!(scrip(&laptop, &["drop", work.path().to_str().ok_or("path")?]).is_err());

    scrip(&laptop, &["sync"])?;
    let out = work.path().join("out");
    std::fs::create_dir(&out)?;
    let out_str = out.to_str().ok_or("path")?;
    let saved = scrip(&phone, &["grab", "-o", out_str])?;
    assert_eq!(saved.trim(), out.join("scan.pdf").display().to_string());
    assert_eq!(std::fs::read(out.join("scan.pdf"))?, data);
    // Never over an existing file unless forced.
    assert!(scrip(&phone, &["grab", "-o", out_str]).is_err());
    assert_eq!(std::fs::read(out.join("scan.pdf"))?, data);
    scrip(&phone, &["grab", "-o", out_str, "--force"])?;

    // Piped, `get` prints the bytes themselves.
    let list = scrip_json(&phone, &["list"])?;
    let id = list["items"][0]["id"].as_str().ok_or("no id")?.to_owned();
    assert_eq!(scrip_bytes(&phone, &["get", &id[id.len() - 8..]])?, data);
    // Burned on the phone, the file is gone from the laptop after a sync.
    scrip(&phone, &["burn", &id])?;
    scrip(&phone, &["sync"])?;
    assert!(scrip(&laptop, &["grab", "-o", out_str, &id]).is_err());
    Ok(())
}

#[test]
fn binary_and_long_stdin_become_files() -> TestResult {
    let d = daemon("solo")?;
    let data = binary_sample(200_000);
    let added = scrip_with_bytes(&d, &["add"], &data)?;
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert!(String::from_utf8(added.stdout)?.contains("clip.bin"));
    let list = scrip_json(&d, &["list"])?;
    let id = list["items"][0]["id"].as_str().ok_or("no id")?.to_owned();
    assert_eq!(list["items"][0]["kind"], "file");
    assert_eq!(scrip_bytes(&d, &["get", &id])?, data);

    // Valid UTF-8 too long for a clip is a text file; short text stays a clip.
    let long = "line of text\n".repeat(5000);
    let added = scrip_with_input(&d, &["add"], &long)?;
    assert!(String::from_utf8(added.stdout)?.contains("clip.txt"));
    scrip_with_input(&d, &["add"], "short note")?;
    let list = scrip_json(&d, &["list"])?;
    let long_id = list["items"][1]["id"].as_str().ok_or("no id")?.to_owned();
    assert_eq!(scrip_bytes(&d, &["get", &long_id])?, long.as_bytes());
    assert_eq!(scrip(&d, &["paste"])?, "short note");

    // A tiny binary blob (not valid UTF-8) is a file too.
    let added = scrip_with_bytes(&d, &["add"], &[0xff, 0x00, 0xfe])?;
    assert!(String::from_utf8(added.stdout)?.contains("clip.bin (3 B)"));
    // Newer files never hide the newest text clip from `paste`.
    assert_eq!(scrip(&d, &["paste"])?, "short note");
    Ok(())
}

/// Gate 1 through the real binaries: the laptop drops a clip while the phone is off and then
/// goes away itself; the phone wakes up later and finds the clip in the spool.
#[test]
fn a_clip_reaches_a_sleeping_device_through_the_spool() -> TestResult {
    let spool = spool_server()?;
    let mut laptop = daemon("laptop")?;
    let mut phone = daemon("phone")?;
    let (invite, join) = pair(&laptop, &phone, "y\n")?;
    assert!(invite.status.success() && join.status.success());

    assert!(scrip(&laptop, &["spool"])?.contains("no spool"));
    assert!(scrip(&laptop, &["spool", "set", "http://example.com"]).is_err());
    scrip(&laptop, &["spool", "set", &spool.url])?;
    // Both devices are up: the setting reaches the phone directly and nothing is uploaded.
    let synced = scrip(&laptop, &["sync"])?;
    assert!(synced.contains("phone: synced"), "{synced}");
    assert!(synced.contains("spool: sent 0"), "{synced}");
    assert!(scrip(&phone, &["spool"])?.contains(&spool.url));
    assert!(scrip(&phone, &["status"])?.contains(&spool.url));

    phone.stop();
    scrip(&laptop, &["add", "written while the phone slept"])?;
    let synced = scrip(&laptop, &["sync"])?;
    assert!(synced.contains("phone: not reached"), "{synced}");
    assert!(synced.contains("spool: sent 1"), "{synced}");
    assert!(scrip(&laptop, &["status"])?.contains("last round: spool: sent 1"));
    laptop.stop();

    // The phone wakes with the laptop gone; its first round drains the spool.
    phone.restart("phone")?;
    let start = Instant::now();
    loop {
        let list = scrip_json(&phone, &["list"])?;
        if texts(&list).contains(&"written while the phone slept".to_owned()) {
            break;
        }
        if start.elapsed() > Duration::from_secs(60) {
            return Err(format!("the clip never arrived: {list}").into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(scrip(&phone, &["paste"])?, "written while the phone slept");
    Ok(())
}

/// `scrip guest` makes a room on the spool; a guest (the same client code a browser guest
/// mirrors) reads it and replies; `scrip guest pull` imports the replies as clips credited to the
/// room; `scrip guest close` deletes everything from the spool.
#[test]
fn a_guest_room_round_trip_through_the_cli() -> TestResult {
    use scrip_core::guest::{GuestRoom, RoomEntry};
    use scrip_proto::guest::{CardBody, GuestCard};

    let spool = spool_server()?;
    let laptop = daemon("laptop")?;
    let dir = tempfile::tempdir()?;
    let photo = dir.path().join("photo.bin");
    std::fs::write(&photo, binary_sample(100_000))?;
    let photo_arg = photo.to_str().ok_or("path")?;

    // Refused before anything is created.
    for bad in [
        vec!["guest", "--spool", &spool.url, "--ttl", "25h", "-t", "x"],
        vec![
            "guest",
            "--spool",
            &spool.url,
            "--web",
            "http://evil.example/",
            "-t",
            "x",
        ],
        vec!["guest", "--spool", &spool.url, "/no/such/file"],
    ] {
        assert!(
            !scrip_with_input(&laptop, &bad, "")?.status.success(),
            "{bad:?}"
        );
    }
    assert!(
        scrip_json(&laptop, &["guest", "list"])?["rooms"]
            .as_array()
            .ok_or("rooms")?
            .is_empty()
    );

    let made = scrip_json(
        &laptop,
        &[
            "guest",
            "--spool",
            &spool.url,
            "--web",
            "https://guest.example/",
            "--ttl",
            "30m",
            "-t",
            "hi there",
            photo_arg,
        ],
    )?;
    let room = made["room"]["room"].as_str().ok_or("room ref")?.to_owned();
    let url = made["room"]["url"].as_str().ok_or("url")?.to_owned();
    assert_eq!(made["room"]["sent"], 2);
    assert!(url.starts_with("https://guest.example/#k="), "{url}");

    // Plain output: just the link on stdout (no QR code into a pipe), default guest page.
    let plain = scrip(
        &laptop,
        &["guest", "--spool", &spool.url, "-t", "second room"],
    )?;
    assert!(
        plain
            .trim()
            .starts_with(scrip_core::guest::DEFAULT_GUEST_WEB),
        "{plain}"
    );
    assert!(!plain.contains('\u{2580}'));
    assert_eq!(plain.lines().count(), 1);

    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let guest = GuestRoom::from_link(&url)?;
        let mut bodies = Vec::new();
        for listed in guest.list().await? {
            if let Some(RoomEntry::Card(card)) = guest.read(&listed).await? {
                bodies.push(card.body);
            }
        }
        assert_eq!(bodies.len(), 2);
        assert!(bodies.contains(&CardBody::Text("hi there".into())));
        assert!(bodies.contains(&CardBody::File {
            name: "photo.bin".into(),
            mime: String::new(),
            bytes: binary_sample(100_000),
        }));
        guest
            .post(&GuestCard::text("reply from the guest", 1))
            .await?;
        guest
            .post(&GuestCard {
                created_ms: 2,
                body: CardBody::File {
                    name: "CON.txt".into(),
                    mime: "text/plain".into(),
                    bytes: b"guest file".to_vec(),
                },
            })
            .await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })?;

    let pulled = scrip(&laptop, &["guest", "pull", &room])?;
    let from = format!("(from guest room {room})");
    assert_eq!(
        pulled.lines().filter(|l| l.contains(&from)).count(),
        2,
        "{pulled}"
    );
    assert!(pulled.contains("reply from the guest"));
    assert!(pulled.contains("_CON.txt"));
    let list = scrip_json(&laptop, &["list"])?;
    assert!(texts(&list).contains(&"reply from the guest".to_owned()));
    // Nothing new the second time.
    let again = scrip_json(&laptop, &["guest", "pull"])?;
    assert!(
        again["report"]["imported"]
            .as_array()
            .ok_or("imported")?
            .is_empty()
    );
    // The imported file is an ordinary clip: grab it.
    scrip(&laptop, &["grab", "-o", dir.path().to_str().ok_or("dir")?])?;
    assert_eq!(std::fs::read(dir.path().join("_CON.txt"))?, b"guest file");

    let rooms = scrip(&laptop, &["guest", "list"])?;
    assert_eq!(rooms.lines().count(), 2, "{rooms}");
    assert!(rooms.contains(&room));
    let closed = scrip(&laptop, &["guest", "close", &room])?;
    assert!(closed.contains("deleted 4 item(s)"), "{closed}");
    runtime.block_on(async {
        // Only the closing marker is left, for guest pages to see.
        assert_eq!(GuestRoom::from_link(&url)?.list().await?.len(), 1);
        Ok::<_, Box<dyn std::error::Error>>(())
    })?;
    let rooms = scrip(&laptop, &["guest", "list"])?;
    assert_eq!(rooms.lines().count(), 2, "{rooms}");
    let closed_line = rooms
        .lines()
        .find(|l| l.starts_with(&room))
        .ok_or("closed room")?;
    assert!(
        closed_line.contains("closed") && !closed_line.contains("#k="),
        "{closed_line}"
    );
    assert!(
        !scrip_with_input(&laptop, &["guest", "pull", &room], "")?
            .status
            .success()
    );
    Ok(())
}

/// The clipboard setting is per device, defaults off, and survives a daemon restart. Both
/// directions need a desktop session, so this only drives the setting over the socket. Linux
/// only: on a Mac `pbpaste` always answers, so turning the setting on here would read a
/// developer's real clipboard.
#[cfg(target_os = "linux")]
#[test]
fn clipboard_watching_is_opt_in_and_survives_a_restart() -> TestResult {
    let mut laptop = daemon("laptop")?;
    let off = scrip_json(&laptop, &["clipboard"])?;
    assert_eq!(off["status"]["enabled"], false);
    assert_eq!(off["status"]["supported"], true);
    assert_eq!(off["status"]["active"], false);
    assert!(scrip(&laptop, &["clipboard"])?.contains("is off"));

    let on = scrip_json(&laptop, &["clipboard", "on"])?;
    assert_eq!(on["status"]["enabled"], true);
    // No Wayland session in the test environment: the setting is on but nothing is running.
    assert_eq!(on["status"]["active"], false);
    assert!(
        on["status"]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("no Wayland session")),
        "{on}"
    );
    assert!(scrip(&laptop, &["clipboard"])?.starts_with("clipboard sync is unavailable:"));

    laptop.restart("laptop")?;
    let after = scrip_json(&laptop, &["clipboard"])?;
    assert_eq!(after["status"]["enabled"], true);
    assert_eq!(after["status"]["supported"], true);

    let off = scrip_json(&laptop, &["clipboard", "off"])?;
    assert_eq!(off["status"]["enabled"], false);
    assert_eq!(off["status"]["detail"], serde_json::Value::Null);
    laptop.restart("laptop")?;
    assert_eq!(
        scrip_json(&laptop, &["clipboard"])?["status"]["enabled"],
        false
    );
    Ok(())
}

/// Arrival notifications are per device, on by default, and survive a restart. They never start
/// a watcher, so this is safe in a test environment.
#[test]
fn clipboard_notifications_are_on_by_default_and_can_be_turned_off() -> TestResult {
    let mut laptop = daemon("laptop")?;
    let status = scrip_json(&laptop, &["clipboard"])?;
    assert_eq!(status["status"]["notify"], true);
    assert!(scrip(&laptop, &["clipboard"])?.contains("incoming clips notify: on"));

    let quiet = scrip_json(&laptop, &["clipboard", "notify", "off"])?;
    assert_eq!(quiet["status"]["notify"], false);
    assert!(scrip(&laptop, &["clipboard", "notify"])?.contains("notify: off"));

    laptop.restart("laptop")?;
    assert_eq!(
        scrip_json(&laptop, &["clipboard"])?["status"]["notify"],
        false
    );

    let loud = scrip_json(&laptop, &["clipboard", "notify", "on"])?;
    assert_eq!(loud["status"]["notify"], true);
    Ok(())
}

/// Removing another device rotates the mesh secret; the removed device stops syncing but keeps
/// what it has. Leaving wipes this device and gives it a fresh identity.
#[test]
fn removing_a_device_and_leaving_the_mesh_over_the_socket() -> TestResult {
    let laptop = daemon("laptop")?;
    let phone = daemon("phone")?;
    pair(&laptop, &phone, "y\n")?;
    let phone_id = scrip_json(&phone, &["status"])?["node_id"]
        .as_str()
        .ok_or("no node id")?
        .to_owned();
    scrip(&phone, &["add", "on the phone"])?;
    scrip(&laptop, &["sync"])?;

    // A device cannot remove itself this way.
    let out = scrip_with_input(&laptop, &["devices", "remove", "laptop"], "y\n")?;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("scrip leave"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Unknown devices are refused.
    let out = scrip_with_input(&laptop, &["devices", "remove", "printer"], "y\n")?;
    assert!(!out.status.success());
    // The confirmation defaults to no.
    let out = scrip_with_input(&laptop, &["devices", "remove", "phone"], "n\n")?;
    assert!(!out.status.success());
    assert!(scrip(&laptop, &["devices"])?.contains("phone"));

    // Confirmed: the device goes and the secret rotates.
    let out = scrip_with_input(&laptop, &["devices", "remove", "phone"], "y\n")?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("removed phone"), "{text}");
    assert!(text.contains("rotated"), "{text}");
    let devices = scrip(&laptop, &["devices"])?;
    assert!(!devices.contains("phone"), "{devices}");
    // An ordinary removal is no conflict, and dismissing is always safe.
    assert!(!scrip(&laptop, &["status"])?.contains("warning"));
    scrip(&laptop, &["devices", "dismiss"])?;

    // The removed device cannot sync any more, but still has its clip.
    let sync = scrip(&phone, &["sync"])?;
    assert!(sync.contains("not reached"), "{sync}");
    assert_eq!(texts(&scrip_json(&phone, &["list"])?), ["on the phone"]);

    // Leaving wipes it and gives it a fresh identity (JSON output names the outcome).
    let left = scrip_json(&phone, &["leave", "--yes"])?;
    assert_eq!(left["kind"], "left");
    let status = scrip_json(&phone, &["status"])?;
    assert_eq!(status["paired"], false);
    assert_ne!(status["node_id"].as_str(), Some(phone_id.as_str()));
    assert!(
        scrip(&phone, &["status"])?.contains("not paired yet"),
        "a fresh device"
    );
    assert_eq!(
        scrip_json(&phone, &["list"])?["items"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );

    // Still fresh and unpaired after a restart.
    let mut phone = phone;
    phone.restart("phone")?;
    assert!(scrip(&phone, &["status"])?.contains("not paired yet"));
    assert_eq!(
        scrip_json(&phone, &["list"])?["items"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    Ok(())
}
