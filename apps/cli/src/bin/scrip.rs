//! `scrip`: the command line for Scrip. Talks to the local `scripd`, which does the work.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use scrip_cli::{
    Clip, classify_input, content_text, feed_line, short_id, spool_line, sync_line, terminal_safe,
};
use scrip_core::files::{MAX_FILE_SIZE, OutputFile, format_size};
use scrip_core::model::MAX_INLINE_TEXT;
use scrip_core::service::ipc::{self, ClientPrompts, FileSink};
use scrip_core::service::{Request, Response};
use scrip_core::{CoreError, Item, ItemKind, Result, now_ms};

/// Share clips between your own devices. New here? Run `scrip start`.
///
/// Clips, links, notes and files you add on one device appear on all your paired devices.
/// `scrip start` shows a checklist of what is set up and the next command to run.
#[derive(Parser, Debug)]
#[command(name = "scrip", version, arg_required_else_help = true)]
struct Cli {
    /// Socket of the local scripd [default: $XDG_RUNTIME_DIR/scrip.sock].
    #[arg(long, global = true, env = "SCRIP_SOCKET")]
    socket: Option<PathBuf>,
    /// Print the raw JSON response instead of text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Add a clip: the arguments, or standard input when there are none. Piped input that is
    /// binary or longer than 32 KiB is added as a file.
    Add { text: Vec<String> },
    /// Add files (up to 1 GiB each). Other devices fetch files up to 64 MiB on their next
    /// sync and larger ones when they are grabbed.
    Drop {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Save a file into a directory: the newest file, or the one given by reference.
    Grab {
        /// The file's reference from `scrip list` [default: the newest file].
        reference: Option<String>,
        /// Directory to save into.
        #[arg(short = 'o', long = "dir", default_value = ".")]
        dir: PathBuf,
        /// Replace a file of the same name in that directory.
        #[arg(short, long)]
        force: bool,
    },
    /// Show recent clips, newest first.
    #[command(alias = "ls")]
    List {
        /// How many to show.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
        /// Only clips matching this search.
        #[arg(short, long)]
        query: Option<String>,
    },
    /// Print a clip's content (by the reference `scrip list` shows). A file's bytes are
    /// printed only into a pipe or redirect (`scrip get ab12 > photo.jpg`).
    Get { id: String },
    /// Print the newest text or link clip (handy in pipes: `scrip paste | less`).
    Paste,
    /// Destroy a clip on every device.
    Burn { id: String },
    /// Keep a clip from expiring.
    Pin { id: String },
    /// Let a pinned clip expire again.
    Unpin { id: String },
    /// Show the shared scratchpad, or replace it with the arguments ("-" reads stdin).
    Pad { text: Vec<String> },
    /// List the devices in this mesh; `remove` removes another device and rotates the mesh
    /// secret (the other device keeps the clips it already has); `dismiss` clears the warning
    /// about a contested removal.
    Devices {
        #[command(subcommand)]
        action: Option<DevicesAction>,
    },
    /// Leave this mesh: the other devices remove this one, and every clip, file and key here is
    /// deleted. This device starts again unpaired.
    Leave {
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Sync with the other devices now (and with the mesh's spool, if it has one).
    Sync,
    /// Show the mesh's Blind Spool, or set it for every device: `set <URL>` or `off`.
    Spool {
        #[command(subcommand)]
        action: Option<SpoolAction>,
    },
    /// Show this device's id, name and mesh.
    Status,
    /// Show what is set up and the next command to run.
    Start,
    /// Invite another device: prints an invite (and a QR code) and waits for it to join.
    Invite {
        /// Do not print the QR code.
        #[arg(long)]
        no_qr: bool,
    },
    /// Join another device's mesh with its invite (this device must have no clips yet).
    Join { ticket: String },
    /// Share with someone who has no Scrip: makes a guest room and prints its link and QR
    /// code. Anyone with the link can read the room and add to it until it expires.
    /// `scrip guest pull` imports what they send back.
    Guest(GuestArgs),
    /// Sync this device's clipboard (Linux and macOS): copies here become clips, and clips from
    /// other devices are pasted in.
    Clipboard {
        #[command(subcommand)]
        action: Option<ClipboardAction>,
    },
}

#[derive(Subcommand, Debug)]
enum DevicesAction {
    /// Remove another device: it stops syncing, and its old key no longer opens new spool
    /// drops. It keeps the clips it already has.
    Remove {
        /// Device name, full id, or a unique id suffix (`scrip devices` shows both).
        device: String,
        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Dismiss the warning about a contested removal (a later one shows again).
    Dismiss,
}

#[derive(Subcommand, Debug)]
enum ClipboardAction {
    /// Save what you copy from now on, paste what other devices copy, and keep doing both
    /// after `scripd` restarts.
    On,
    /// Stop syncing the clipboard in either direction.
    Off,
    /// Show, turn on or turn off the notification shown when a clip from another device is put
    /// on the clipboard. It names the device and previews the clip.
    Notify {
        #[command(subcommand)]
        action: Option<NotifyAction>,
    },
}

#[derive(Subcommand, Debug)]
enum NotifyAction {
    /// Announce incoming clips; this is the default.
    On,
    /// Stop announcing incoming clips. They still arrive on the clipboard.
    Off,
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
struct GuestArgs {
    #[command(subcommand)]
    action: Option<GuestAction>,
    /// How long the room lives: 1h by default, at most 24h (also 30m, 90s).
    #[arg(long, default_value = "1h")]
    ttl: String,
    /// Text to share (repeatable); a lone http(s) URL is shared as a link.
    #[arg(short = 't', long = "text")]
    texts: Vec<String>,
    /// Spool that holds the room [default: the mesh's spool]. Its CORS settings must allow the
    /// guest page's origin.
    #[arg(long)]
    spool: Option<String>,
    /// Guest page the link opens [default: the project's hosted page].
    #[arg(long, env = "SCRIP_GUEST_WEB")]
    web: Option<String>,
    /// Do not print the QR code.
    #[arg(long)]
    no_qr: bool,
    /// Files to share (each just under 25 MiB at most). Name a file called like a subcommand `./list`.
    files: Vec<PathBuf>,
}

#[derive(Subcommand, Debug)]
enum GuestAction {
    /// Show this device's open guest rooms and their links.
    List,
    /// Import what guests put in a room (every open room by default) into your clips.
    Pull { room: Option<String> },
    /// Close a room: delete its items, tell guest pages it is closed, and keep deleting what
    /// link holders add until the room's items could no longer exist on the spool.
    Close { room: String },
}

#[derive(Subcommand, Debug)]
enum SpoolAction {
    /// Use this spool for the whole mesh (https; the URL's host must be the spool's
    /// SCRIP_SPOOL_AUDIENCE).
    Set { url: String },
    /// Stop using a spool.
    Off,
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // Errors can carry text from other devices (e.g. a peer's close reason).
            eprintln!("scrip: {}", terminal_safe(&e.to_string(), false));
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let socket = cli
        .socket
        .clone()
        .or_else(scrip_cli::default_socket)
        .ok_or_else(|| CoreError::Invalid("no socket path; pass --socket".into()))?;
    let request = match &cli.command {
        Command::Start => return start(&socket, cli.json),
        Command::Drop { files } => return drop_files(&socket, files, cli.json),
        Command::Grab {
            reference,
            dir,
            force,
        } => return grab(&socket, reference.as_deref(), dir, *force, cli.json),
        Command::Get { id } => return get(&socket, id, cli.json),
        Command::Guest(GuestArgs {
            action: None,
            ttl,
            texts,
            spool,
            web,
            no_qr,
            files,
        }) => {
            let request = Request::GuestCreate {
                ttl_secs: scrip_core::guest::parse_ttl(ttl)?,
                spool: spool.clone(),
                web: web.clone(),
                texts: texts.clone(),
            };
            return guest_create(&socket, request, files, *no_qr, cli.json);
        }
        Command::Guest(GuestArgs {
            action: Some(GuestAction::List),
            ..
        }) => Request::GuestRooms,
        Command::Guest(GuestArgs {
            action: Some(GuestAction::Pull { room }),
            ..
        }) => Request::GuestPull { room: room.clone() },
        Command::Guest(GuestArgs {
            action: Some(GuestAction::Close { room }),
            ..
        }) => Request::GuestClose { room: room.clone() },
        Command::Add { text } if is_stdin(text) => match read_clip()? {
            Clip::Text(text) => Request::Add { text },
            Clip::File { name, prefix } => {
                let mut source = std::io::Cursor::new(prefix).chain(std::io::stdin().lock());
                let response = ipc::send_file(&socket, name, &mut source)?;
                return finish(&cli, response);
            }
        },
        Command::Add { text } => Request::Add {
            text: text.join(" "),
        },
        Command::List { limit, query } => Request::List {
            limit: *limit,
            query: query.clone(),
            kinds: None,
        },
        Command::Paste => Request::List {
            limit: 1,
            query: None,
            kinds: Some(vec![ItemKind::Text, ItemKind::Link]),
        },
        Command::Burn { id } => Request::Burn { id: id.clone() },
        Command::Pin { id } => Request::Pin {
            id: id.clone(),
            pinned: true,
        },
        Command::Unpin { id } => Request::Pin {
            id: id.clone(),
            pinned: false,
        },
        Command::Pad { text } if text.is_empty() => Request::Pad,
        Command::Pad { text } => Request::SetPad {
            base: None,
            text: if text.len() == 1 && text[0] == "-" {
                read_stdin()?
            } else {
                text.join(" ")
            },
        },
        Command::Devices { action: None } => Request::Devices,
        Command::Devices {
            action: Some(DevicesAction::Remove { device, yes }),
        } => return remove_device(&socket, device, *yes, cli.json),
        Command::Devices {
            action: Some(DevicesAction::Dismiss),
        } => Request::DismissRemovalConflict,
        Command::Leave { yes } => return leave(&socket, *yes, cli.json),
        Command::Sync => Request::Sync,
        Command::Status | Command::Spool { action: None } => Request::Status,
        Command::Spool {
            action: Some(SpoolAction::Set { url }),
        } => Request::SetSpool {
            url: Some(url.clone()),
        },
        Command::Spool {
            action: Some(SpoolAction::Off),
        } => Request::SetSpool { url: None },
        Command::Invite { .. } => Request::Invite,
        Command::Join { ticket } => Request::Join {
            ticket: ticket.clone(),
        },
        Command::Clipboard { action: None } => Request::Clipboard,
        Command::Clipboard {
            action: Some(ClipboardAction::On),
        } => Request::SetClipboard { enabled: true },
        Command::Clipboard {
            action: Some(ClipboardAction::Off),
        } => Request::SetClipboard { enabled: false },
        Command::Clipboard {
            action: Some(ClipboardAction::Notify { action: None }),
        } => Request::Clipboard,
        Command::Clipboard {
            action:
                Some(ClipboardAction::Notify {
                    action: Some(NotifyAction::On),
                }),
        } => Request::SetClipboardNotify { enabled: true },
        Command::Clipboard {
            action:
                Some(ClipboardAction::Notify {
                    action: Some(NotifyAction::Off),
                }),
        } => Request::SetClipboardNotify { enabled: false },
    };
    let mut terminal = Terminal {
        joining: matches!(cli.command, Command::Join { .. }),
        qr: matches!(cli.command, Command::Invite { no_qr: false }) && !cli.json,
    };
    let response = ipc::call(&socket, &request, &mut terminal)?;
    finish(&cli, response)
}

fn finish(cli: &Cli, response: Response) -> Result<()> {
    if cli.json {
        return print_json(&response);
    }
    print_response(&cli.command, response)
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    let json =
        serde_json::to_string_pretty(value).map_err(|e| CoreError::Invalid(e.to_string()))?;
    println!("{json}");
    Ok(())
}

/// Reads the current state and prints what is set up, plus the next command to run. A missing
/// daemon gets instructions rather than an error.
fn start(socket: &Path, json: bool) -> Result<()> {
    let report = match ipc::call(socket, &Request::Status, &mut NoTerminal) {
        Ok(Response::Status(status)) => {
            let devices = match ipc::call(socket, &Request::Devices, &mut NoTerminal)? {
                Response::Devices { devices } => devices,
                _ => return Err(CoreError::Invalid("unexpected reply from scripd".into())),
            };
            let clipboard = match ipc::call(socket, &Request::Clipboard, &mut NoTerminal)? {
                Response::Clipboard { status } => status,
                _ => return Err(CoreError::Invalid("unexpected reply from scripd".into())),
            };
            scrip_cli::start_report(&status, &devices, &clipboard)
        }
        Ok(_) => return Err(CoreError::Invalid("unexpected reply from scripd".into())),
        Err(e) => scrip_cli::start_unreachable(&e.to_string()),
    };
    if json {
        return print_json(&report);
    }
    for line in scrip_cli::start_lines(&report) {
        println!("{line}");
    }
    Ok(())
}

/// Adds each file, streaming it to the daemon; stops at the first one that fails.
fn drop_files(socket: &Path, files: &[PathBuf], json: bool) -> Result<()> {
    for path in files {
        let shown = terminal_safe(&path.display().to_string(), false);
        let mut file = std::fs::File::open(path)
            .map_err(|e| CoreError::Invalid(format!("cannot open {shown}: {e}")))?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(CoreError::Invalid(format!("{shown} is not a regular file")));
        }
        if meta.len() > MAX_FILE_SIZE {
            return Err(CoreError::Invalid(format!(
                "{shown} is larger than the {} limit",
                format_size(MAX_FILE_SIZE)
            )));
        }
        let name = path
            .file_name()
            .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
        let response = ipc::send_file(socket, &name, &mut file)?;
        if json {
            print_json(&response)?;
        } else if let Response::Item { item } = &response {
            let label = scrip_cli::file_label(item).unwrap_or_default();
            println!("added {}  {label}", short_id(&item.id));
        }
    }
    Ok(())
}

/// Creates a guest room, puts the files in it, and prints its link (and QR code on a terminal).
/// Files are checked before the room is made.
fn guest_create(
    socket: &Path,
    request: Request,
    files: &[PathBuf],
    no_qr: bool,
    json: bool,
) -> Result<()> {
    let max = u64::try_from(scrip_core::guest::MAX_GUEST_FILE).unwrap_or(u64::MAX);
    let mut opened = Vec::new();
    for path in files {
        let shown = terminal_safe(&path.display().to_string(), false);
        let file = std::fs::File::open(path)
            .map_err(|e| CoreError::Invalid(format!("cannot open {shown}: {e}")))?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(CoreError::Invalid(format!("{shown} is not a regular file")));
        }
        if meta.len() > max {
            return Err(CoreError::Invalid(format!(
                "{shown} is larger than the {} a guest room item holds",
                format_size(max)
            )));
        }
        let name = path
            .file_name()
            .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
        opened.push((name, file));
    }
    let mut response = ipc::call(socket, &request, &mut NoTerminal)?;
    for (name, mut file) in opened {
        let Response::GuestRoom { room } = &response else {
            return Err(CoreError::Invalid("unexpected reply from scripd".into()));
        };
        let reference = room.room.clone();
        response = ipc::send_guest_file(socket, &reference, &name, &mut file).map_err(|e| {
            CoreError::Invalid(format!(
                "{e} (room {reference} is open; `scrip guest close {reference}` removes it)"
            ))
        })?;
    }
    if json {
        return print_json(&response);
    }
    let Response::GuestRoom { room } = response else {
        return Err(CoreError::Invalid("unexpected reply from scripd".into()));
    };
    let mut out = std::io::stdout().lock();
    if !no_qr && std::io::stdout().is_terminal() {
        match scrip_cli::qr_lines(&room.url) {
            Ok(lines) => {
                for line in lines {
                    writeln!(out, "{line}")?;
                }
            }
            Err(e) => eprintln!("no QR code: {e}"),
        }
    }
    writeln!(out, "{}", room.url)?;
    let now = u64::try_from(now_ms() / 1000).unwrap_or(0);
    eprintln!(
        "room {}: {} item(s), expires in {}. Anyone with this link can read the room and add to \
         it until then. Import replies with `scrip guest pull {}`.",
        room.room,
        room.sent,
        scrip_cli::remaining(now, room.expires_at),
        room.room
    );
    Ok(())
}

/// Removes another device: resolves the reference, asks for confirmation, and calls the daemon.
fn remove_device(socket: &Path, reference: &str, yes: bool, json: bool) -> Result<()> {
    let devices = match ipc::call(socket, &Request::Devices, &mut NoTerminal)? {
        Response::Devices { devices } => devices,
        _ => return Err(CoreError::Invalid("unexpected reply from scripd".into())),
    };
    let found = scrip_core::service::resolve_device_reference(reference, &devices)?;
    if found.this_device {
        return Err(CoreError::Invalid(
            "use `scrip leave` to remove this device from the mesh".into(),
        ));
    }
    let name = terminal_safe(&found.name, false);
    let who = if name.is_empty() {
        short_id(&found.node_id).to_owned()
    } else {
        format!("{name} ({})", short_id(&found.node_id))
    };
    if !yes
        && !confirm(&format!(
            "{who} will stop syncing. It keeps the clips it already has.\nRemove it? [y/N] "
        ))?
    {
        return Err(CoreError::Invalid("not removed".into()));
    }
    let response = ipc::call(
        socket,
        &Request::RemoveDevice {
            device: found.node_id,
        },
        &mut NoTerminal,
    )?;
    if json {
        return print_json(&response);
    }
    let Response::Removed {
        name,
        epoch,
        reached,
        unreached,
        ..
    } = response
    else {
        return Err(CoreError::Invalid("unexpected reply from scripd".into()));
    };
    let name = terminal_safe(&name, false);
    println!("removed {name}; the mesh secret was rotated (epoch {epoch}).");
    if reached > 0 {
        println!("{reached} other device(s) received the new secret now.");
    }
    for id in unreached {
        eprintln!(
            "{} is offline; it gets the new secret at its next sync with any remaining device.",
            short_id(&id)
        );
    }
    Ok(())
}

/// Leaves the mesh: asks for a strong confirmation, then lets the daemon notify the others and
/// wipe this device.
fn leave(socket: &Path, yes: bool, json: bool) -> Result<()> {
    if !yes
        && !confirm(
            "This removes this device from the mesh and deletes every clip, file and key on it.\
             \nThe other devices keep the clips they already have. This cannot be undone.\n\
             Leave this mesh? [y/N] ",
        )?
    {
        return Err(CoreError::Invalid("not left".into()));
    }
    let response = ipc::call(socket, &Request::Leave, &mut NoTerminal)?;
    if json {
        return print_json(&response);
    }
    let Response::Left {
        notified,
        unreached,
    } = response
    else {
        return Err(CoreError::Invalid("unexpected reply from scripd".into()));
    };
    println!("left the mesh; this device is fresh and unpaired.");
    match notified.first() {
        Some(id) => println!(
            "{} removed it; the other devices learn from it at their next sync.",
            short_id(id)
        ),
        None => eprintln!(
            "no other device was reachable, so none removed this one: remove it from another \
             device with `scrip devices remove`."
        ),
    }
    for id in unreached {
        eprintln!("{} was offline.", short_id(&id));
    }
    Ok(())
}

/// Asks a yes/no question on the terminal; anything but an explicit yes is a no.
fn confirm(question: &str) -> Result<bool> {
    eprint!("{question}");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return Ok(false);
    }
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES"))
}

/// Prompts for requests that never pair.
struct NoTerminal;

impl ClientPrompts for NoTerminal {
    fn ticket(&mut self, _ticket: &str) {}

    fn confirm(&mut self, _peer_id: &str, _peer_name: &str, _code: &str) -> bool {
        false
    }
}

/// Saves a file item into `dir` (never over an existing file unless `force`).
fn grab(socket: &Path, reference: Option<&str>, dir: &Path, force: bool, json: bool) -> Result<()> {
    if !dir.is_dir() {
        return Err(CoreError::Invalid(format!(
            "{} is not a directory",
            terminal_safe(&dir.display().to_string(), false)
        )));
    }
    let id = match reference {
        Some(r) => r.to_owned(),
        None => {
            newest(socket, ItemKind::File)
                .ok_or_else(|| CoreError::Invalid("no files yet".into()))??
                .id
        }
    };
    let mut sink = DirSink {
        dir: dir.to_owned(),
        output: None,
    };
    let item = ipc::read_file(socket, &id, &mut sink)?;
    let output = sink
        .output
        .ok_or_else(|| CoreError::Invalid("scripd sent no file".into()))?;
    let path = output.commit(force)?;
    if json {
        return print_json(&Response::Item { item });
    }
    println!("{}", terminal_safe(&path.display().to_string(), false));
    Ok(())
}

/// Prints an item's content; a file's bytes only when stdout is not a terminal.
fn get(socket: &Path, id: &str, json: bool) -> Result<()> {
    let request = Request::Get { id: id.to_owned() };
    let response = ipc::call(
        socket,
        &request,
        &mut Terminal {
            joining: false,
            qr: false,
        },
    )?;
    if json {
        return print_json(&response);
    }
    let Response::Item { item } = response else {
        return Err(CoreError::Invalid("unexpected reply from scripd".into()));
    };
    if item.kind != ItemKind::File {
        return print_text(
            &item,
            "this clip's content is not here yet; run `scrip sync`",
        );
    }
    if std::io::stdout().is_terminal() {
        return Err(CoreError::Invalid(
            "this is a file; save it with `scrip grab <ref>`, or redirect: `scrip get <ref> > out`"
                .into(),
        ));
    }
    let mut sink = StdoutSink(std::io::stdout().lock());
    ipc::read_file(socket, &item.id, &mut sink)?;
    Ok(())
}

/// The newest feed item of `kind`, if any (the daemon filters, so older items of other kinds
/// never travel).
fn newest(socket: &Path, kind: ItemKind) -> Option<Result<Item>> {
    let request = Request::List {
        limit: 1,
        query: None,
        kinds: Some(vec![kind]),
    };
    match ipc::call(
        socket,
        &request,
        &mut Terminal {
            joining: false,
            qr: false,
        },
    ) {
        Ok(Response::Items { items, .. }) => items.into_iter().next().map(Ok),
        Ok(_) => Some(Err(CoreError::Invalid(
            "unexpected reply from scripd".into(),
        ))),
        Err(e) => Some(Err(e)),
    }
}

fn print_text(item: &Item, missing: &str) -> Result<()> {
    let text = content_text(item).ok_or_else(|| CoreError::Invalid(missing.into()))?;
    write_content(&mut std::io::stdout().lock(), &text)
}

/// Writes a received file into a directory, under its sanitized name.
struct DirSink {
    dir: PathBuf,
    output: Option<OutputFile>,
}

impl FileSink for DirSink {
    fn begin(&mut self, item: &Item, _size: u64) -> Result<&mut dyn Write> {
        let name = item
            .content
            .as_ref()
            .and_then(|c| c.title.as_deref())
            .unwrap_or("file");
        let output = self.output.insert(OutputFile::create(&self.dir, name)?);
        Ok(output.file()?)
    }
}

struct StdoutSink<'a>(std::io::StdoutLock<'a>);

impl FileSink for StdoutSink<'_> {
    fn begin(&mut self, _item: &Item, _size: u64) -> Result<&mut dyn Write> {
        Ok(&mut self.0)
    }
}

fn print_response(command: &Command, response: Response) -> Result<()> {
    let mut out = std::io::stdout().lock();
    match (command, response) {
        (Command::Paste, Response::Items { items, .. }) => {
            let item = items
                .first()
                .ok_or_else(|| CoreError::Invalid("no clips yet".into()))?;
            let text = content_text(item).ok_or_else(|| {
                CoreError::Invalid(
                    "the newest clip's content is not here yet; run `scrip sync`".into(),
                )
            })?;
            write_content(&mut out, &text)?;
        }
        (_, Response::Item { item }) if item.kind == ItemKind::File => {
            let label = scrip_cli::file_label(&item).unwrap_or_default();
            writeln!(out, "added {}  {label}", short_id(&item.id))?;
        }
        (_, Response::Item { item }) => writeln!(out, "added {}", short_id(&item.id))?,
        (_, Response::Items { items, not_here }) => {
            if items.is_empty() {
                eprintln!("no clips");
            }
            let now = now_ms();
            for item in &items {
                let mut line = feed_line(item, now);
                if item.content.is_some() && not_here.contains(&item.id) {
                    line.push_str("  [not downloaded; `scrip grab` fetches it]");
                }
                writeln!(out, "{line}")?;
            }
        }
        (_, Response::Pad { text }) => write_content(&mut out, &text)?,
        (_, Response::Devices { devices }) => {
            for d in devices {
                let me = if d.this_device { "  (this device)" } else { "" };
                let name = terminal_safe(&d.name, false);
                writeln!(out, "{}  {name}{me}", short_id(&d.node_id))?;
            }
        }
        (
            _,
            Response::Removed {
                name,
                epoch,
                reached,
                unreached,
                ..
            },
        ) => {
            writeln!(
                out,
                "removed {}; the mesh secret was rotated (epoch {epoch})",
                terminal_safe(&name, false)
            )?;
            if reached > 0 {
                writeln!(out, "{reached} other device(s) received the new secret now")?;
            }
            for id in unreached {
                eprintln!(
                    "{} is offline; it gets the new secret at its next sync",
                    short_id(&id)
                );
            }
        }
        (
            _,
            Response::Left {
                notified,
                unreached,
            },
        ) => {
            writeln!(out, "left the mesh; this device is fresh and unpaired")?;
            for id in &notified {
                writeln!(out, "  {}  removed this device", short_id(id))?;
            }
            for id in &unreached {
                writeln!(out, "  {}  was offline", short_id(id))?;
            }
        }
        (_, Response::Synced { results, spool }) => {
            if results.is_empty() {
                eprintln!("no other devices yet; pair one with `scrip invite`");
            }
            for r in &results {
                writeln!(out, "{}", sync_line(r))?;
            }
            if let Some(spool) = &spool {
                writeln!(out, "{}", spool_line(spool))?;
            }
        }
        (Command::Spool { .. }, Response::Status(s)) => match &s.spool {
            Some(url) => {
                writeln!(out, "{}", terminal_safe(url, false))?;
                if let Some(last) = &s.spool_last {
                    writeln!(out, "{}", spool_line(last))?;
                }
            }
            None => writeln!(out, "no spool; set one with `scrip spool set <URL>`")?,
        },
        (_, Response::Status(s)) => {
            let name = terminal_safe(&s.name, false);
            writeln!(out, "device   {name} ({})", short_id(&s.node_id))?;
            writeln!(out, "node id  {}", s.node_id)?;
            let mesh = if s.paired {
                format!("paired, {} devices", s.devices)
            } else {
                "not paired yet".to_owned()
            };
            writeln!(out, "mesh     {mesh}")?;
            writeln!(out, "clips    {}", s.items)?;
            if s.removal_conflict {
                writeln!(
                    out,
                    "warning  a device being removed tried to remove another at the same time; \
                     it was ignored, or both were removed if they removed each other (check \
                     `scrip devices`, then `scrip devices dismiss`)"
                )?;
            }
            let spool = s
                .spool
                .as_deref()
                .map_or_else(|| "off".to_owned(), |url| terminal_safe(url, false));
            writeln!(out, "spool    {spool}")?;
            if let Some(last) = &s.spool_last {
                writeln!(out, "         last round: {}", spool_line(last))?;
            }
        }
        (_, Response::Approved { peer_name, .. }) => {
            let name = terminal_safe(&peer_name, false);
            writeln!(out, "approved {name}; it is joining and syncing now")?;
        }
        (_, Response::Joined { synced: true, .. }) => writeln!(out, "joined the mesh and synced")?,
        (_, Response::Joined { synced: false, .. }) => writeln!(
            out,
            "joined the mesh; the first sync did not finish and will continue in the background"
        )?,
        (
            Command::Spool {
                action: Some(SpoolAction::Set { .. }),
            },
            Response::Done,
        ) => writeln!(
            out,
            "spool set for every device; it applies from their next sync"
        )?,
        (
            Command::Spool {
                action: Some(SpoolAction::Off),
            },
            Response::Done,
        ) => writeln!(out, "spool turned off for every device")?,
        (_, Response::GuestRoom { room }) => writeln!(out, "{}", room.url)?,
        (_, Response::GuestRooms { rooms }) => {
            if rooms.is_empty() {
                eprintln!("no open guest rooms; make one with `scrip guest`");
            }
            let now = u64::try_from(now_ms() / 1000).unwrap_or(0);
            for r in rooms {
                if r.state == scrip_core::guest::RoomState::Open {
                    writeln!(
                        out,
                        "{}  open, expires in {}  sent {}  received {}  {}",
                        r.room,
                        scrip_cli::remaining(now, r.expires_at),
                        r.sent,
                        r.received,
                        terminal_safe(&r.url, false)
                    )?;
                } else {
                    // The link is not shown again: the room is over.
                    writeln!(
                        out,
                        "{}  {} (still deleting anything added to it)",
                        r.room,
                        r.state.as_str()
                    )?;
                }
            }
        }
        (_, Response::GuestPulled { report }) => {
            let now = now_ms();
            for item in &report.imported {
                let from = terminal_safe(&item.author, false);
                writeln!(out, "{}  (from {from})", feed_line(item, now))?;
            }
            if report.imported.is_empty() {
                eprintln!("nothing new from {} room(s)", report.rooms);
            }
            if report.rejected > 0 {
                eprintln!("refused {} unreadable item(s)", report.rejected);
            }
            if report.failed > 0 || report.more {
                eprintln!("more is waiting; run `scrip guest pull` again");
            }
            for e in &report.errors {
                eprintln!("{}", terminal_safe(e, false));
            }
        }
        (
            _,
            Response::GuestClosed {
                room,
                deleted,
                forget_at,
            },
        ) => {
            let now = u64::try_from(now_ms() / 1000).unwrap_or(0);
            writeln!(
                out,
                "closed room {room}; deleted {deleted} item(s) from the spool. Anyone with the \
                 link can still write to it, so this device keeps deleting what appears there \
                 for {} more.",
                scrip_cli::remaining(now, forget_at)
            )?;
        }
        (_, Response::Clipboard { status }) => {
            writeln!(out, "{}", scrip_cli::clipboard_line(&status))?;
            writeln!(out, "{}", scrip_cli::notify_line(&status))?;
        }
        (_, Response::Done) => {}
    }
    Ok(())
}

/// Writes content exactly when piped. On a terminal, controls that could rewrite the screen are
/// neutralised (clips come from other devices) and a final newline is added.
fn write_content(out: &mut impl Write, text: &str) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        out.write_all(text.as_bytes())?;
        return Ok(());
    }
    out.write_all(terminal_safe(text, true).as_bytes())?;
    if !text.ends_with('\n') {
        out.write_all(b"\n")?;
    }
    Ok(())
}

/// Whether `scrip add` takes its clip from standard input.
fn is_stdin(args: &[String]) -> bool {
    args.is_empty() || (args.len() == 1 && args[0] == "-")
}

/// Reads enough of standard input to classify it (see [`classify_input`]).
fn read_clip() -> Result<Clip> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(CoreError::Invalid(
            "nothing to add: pass text, or pipe it in (`echo hi | scrip add`)".into(),
        ));
    }
    let limit = u64::try_from(MAX_INLINE_TEXT + 1).unwrap_or(u64::MAX);
    let mut prefix = Vec::new();
    stdin.lock().take(limit).read_to_end(&mut prefix)?;
    let complete = prefix.len() <= MAX_INLINE_TEXT;
    Ok(classify_input(prefix, complete))
}

/// Reads standard input exactly as given, refusing more than one request can carry.
fn read_stdin() -> Result<String> {
    // The scratchpad is the largest thing a request carries; JSON escaping it still fits a line.
    let max = scrip_core::doc::MAX_SCRATCHPAD;
    let mut text = String::new();
    let limit = u64::try_from(max).unwrap_or(u64::MAX);
    std::io::stdin().take(limit + 1).read_to_string(&mut text)?;
    if text.len() > max {
        return Err(CoreError::Invalid("input is too large for one clip".into()));
    }
    Ok(text)
}

/// Shows invites and asks pairing questions on the terminal.
struct Terminal {
    /// This device is the one joining (it confirms once the inviter accepted the invite).
    joining: bool,
    /// Print a QR code for the invite (a terminal, not `--json` or `--no-qr`).
    qr: bool,
}

impl ClientPrompts for Terminal {
    fn ticket(&mut self, ticket: &str) {
        println!("{ticket}");
        if self.qr && std::io::stdout().is_terminal() {
            // The QR opens the app from a phone's camera straight into pairing.
            match scrip_cli::pair_link(ticket).and_then(|link| scrip_cli::qr_lines(&link)) {
                Ok(lines) => {
                    println!();
                    for line in lines {
                        println!("{line}");
                    }
                    println!();
                }
                Err(e) => eprintln!("no QR code: {e}"),
            }
        }
        let _ = std::io::stdout().flush();
        eprintln!();
        eprintln!("On the other device, run:  scrip join <the invite above>");
        eprintln!("Or open the QR code with the phone's camera.");
        eprintln!("Waiting for it (the invite is valid for 10 minutes)…");
    }

    fn confirm(&mut self, peer_id: &str, peer_name: &str, code: &str) -> bool {
        let who = if peer_name.is_empty() {
            short_id(peer_id).to_owned()
        } else {
            format!(
                "{} ({})",
                terminal_safe(peer_name, false),
                short_id(peer_id)
            )
        };
        eprintln!();
        eprintln!("Pairing with {who}");
        eprintln!("Code: {}", terminal_safe(code, false));
        if self.joining {
            eprintln!("Both devices show this code now; the other device must show the same.");
            eprint!("Continue? [y/N] ");
        } else {
            eprint!("Does the other device show exactly this code? [y/N] ");
        }
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES")
    }

    fn waiting(&mut self, _peer_name: &str) {
        // The invite is only reported as done once the joining device has been admitted.
        eprintln!("Waiting for the other device…");
    }
}
