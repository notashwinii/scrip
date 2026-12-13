//! `scrip`: the command line for Scrip. Talks to the local `scripd`, which does the work.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use scrip_cli::{content_text, feed_line, short_id, sync_line};
use scrip_core::service::ipc::{self, ClientPrompts};
use scrip_core::service::{Request, Response};
use scrip_core::{CoreError, Result, now_ms};

/// Share clips, links and notes between your own devices.
#[derive(Parser, Debug)]
#[command(name = "scrip", version)]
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
    /// Add a clip: the arguments, or standard input when there are none.
    Add { text: Vec<String> },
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
    /// Print a clip's content (by the reference `scrip list` shows).
    Get { id: String },
    /// Print the newest clip's content (handy in pipes: `scrip paste | less`).
    Paste,
    /// Destroy a clip on every device.
    Burn { id: String },
    /// Keep a clip from expiring.
    Pin { id: String },
    /// Let a pinned clip expire again.
    Unpin { id: String },
    /// Show the shared scratchpad, or replace it with the arguments ("-" reads stdin).
    Pad { text: Vec<String> },
    /// List the devices in this mesh.
    Devices,
    /// Sync with the other devices now.
    Sync,
    /// Show this device's id, name and mesh.
    Status,
    /// Invite another device: prints an invite and waits for it to join.
    Invite,
    /// Join another device's mesh with its invite (this device must have no clips yet).
    Join { ticket: String },
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("scrip: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let socket = cli
        .socket
        .or_else(scrip_cli::default_socket)
        .ok_or_else(|| CoreError::Invalid("no socket path; pass --socket".into()))?;
    let request = match &cli.command {
        Command::Add { text } => Request::Add {
            text: args_or_stdin(text)?,
        },
        Command::List { limit, query } => Request::List {
            limit: *limit,
            query: query.clone(),
        },
        Command::Get { id } => Request::Get { id: id.clone() },
        Command::Paste => Request::List {
            limit: 1,
            query: None,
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
            text: if text.len() == 1 && text[0] == "-" {
                read_stdin()?
            } else {
                text.join(" ")
            },
        },
        Command::Devices => Request::Devices,
        Command::Sync => Request::Sync,
        Command::Status => Request::Status,
        Command::Invite => Request::Invite,
        Command::Join { ticket } => Request::Join {
            ticket: ticket.clone(),
        },
    };
    let response = ipc::call(&socket, &request, &mut Terminal)?;
    if cli.json {
        let json = serde_json::to_string_pretty(&response)
            .map_err(|e| CoreError::Invalid(e.to_string()))?;
        println!("{json}");
        return Ok(());
    }
    print_response(&cli.command, response)
}

fn print_response(command: &Command, response: Response) -> Result<()> {
    let mut out = std::io::stdout().lock();
    match (command, response) {
        (Command::Paste, Response::Items { items }) => {
            let item = items
                .first()
                .ok_or_else(|| CoreError::Invalid("no clips yet".into()))?;
            write_content(&mut out, &content_text(item).unwrap_or_default())?;
        }
        (Command::Get { .. }, Response::Item { item }) => {
            let text = content_text(&item).ok_or_else(|| {
                CoreError::Invalid("this clip's content is not here yet; run `scrip sync`".into())
            })?;
            write_content(&mut out, &text)?;
        }
        (_, Response::Item { item }) => writeln!(out, "added {}", short_id(&item.id))?,
        (_, Response::Items { items }) => {
            if items.is_empty() {
                eprintln!("no clips");
            }
            let now = now_ms();
            for item in &items {
                writeln!(out, "{}", feed_line(item, now))?;
            }
        }
        (_, Response::Pad { text }) => write_content(&mut out, &text)?,
        (_, Response::Devices { devices }) => {
            for d in devices {
                let me = if d.this_device { "  (this device)" } else { "" };
                writeln!(out, "{}  {}{me}", short_id(&d.node_id), d.name)?;
            }
        }
        (_, Response::Synced { results }) => {
            if results.is_empty() {
                eprintln!("no other devices yet; pair one with `scrip invite`");
            }
            for r in &results {
                writeln!(out, "{}", sync_line(r))?;
            }
        }
        (_, Response::Status(s)) => {
            writeln!(out, "device   {} ({})", s.name, short_id(&s.node_id))?;
            writeln!(out, "node id  {}", s.node_id)?;
            let mesh = if s.paired {
                format!("paired, {} devices", s.devices)
            } else {
                "not paired yet".to_owned()
            };
            writeln!(out, "mesh     {mesh}")?;
            writeln!(out, "clips    {}", s.items)?;
        }
        (_, Response::Approved { peer_name, .. }) => {
            writeln!(out, "approved {peer_name}; it is joining and syncing now")?;
        }
        (_, Response::Joined { .. }) => writeln!(out, "joined the mesh and synced")?,
        (_, Response::Done) => {}
    }
    Ok(())
}

/// Writes content as-is, adding a final newline only on a terminal (pipes get exact bytes).
fn write_content(out: &mut impl Write, text: &str) -> Result<()> {
    out.write_all(text.as_bytes())?;
    if std::io::stdout().is_terminal() && !text.ends_with('\n') {
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn args_or_stdin(args: &[String]) -> Result<String> {
    if args.is_empty() || (args.len() == 1 && args[0] == "-") {
        if std::io::stdin().is_terminal() && args.is_empty() {
            return Err(CoreError::Invalid(
                "nothing to add: pass text, or pipe it in (`echo hi | scrip add`)".into(),
            ));
        }
        return read_stdin();
    }
    Ok(args.join(" "))
}

fn read_stdin() -> Result<String> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    // A single trailing newline is how shells end input, not part of the clip.
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    Ok(text)
}

/// Shows invites and asks pairing questions on the terminal.
struct Terminal;

impl ClientPrompts for Terminal {
    fn ticket(&mut self, ticket: &str) {
        println!("{ticket}");
        let _ = std::io::stdout().flush();
        eprintln!();
        eprintln!("On the other device, run:  scrip join <the invite above>");
        eprintln!("Waiting for it (the invite is valid for 10 minutes)…");
    }

    fn confirm(&mut self, peer_id: &str, peer_name: &str, code: &str) -> bool {
        let who = if peer_name.is_empty() {
            short_id(peer_id).to_owned()
        } else {
            format!("{peer_name} ({})", short_id(peer_id))
        };
        eprintln!();
        eprintln!("Pairing with {who}");
        eprintln!("Code: {code}");
        eprint!("Does the other device show exactly this code? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES")
    }
}
