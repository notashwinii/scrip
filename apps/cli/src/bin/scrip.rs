//! `scrip`: the command line for Scrip. Talks to the local `scripd`, which does the work.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use scrip_cli::{content_text, feed_line, short_id, sync_line, terminal_safe};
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
            // Errors can carry text from other devices (e.g. a peer's close reason).
            eprintln!("scrip: {}", terminal_safe(&e.to_string(), false));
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
    let mut terminal = Terminal {
        joining: matches!(cli.command, Command::Join { .. }),
    };
    let response = ipc::call(&socket, &request, &mut terminal)?;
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
            let text = content_text(item).ok_or_else(|| {
                CoreError::Invalid(
                    "the newest clip's content is not here yet; run `scrip sync`".into(),
                )
            })?;
            write_content(&mut out, &text)?;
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
                let name = terminal_safe(&d.name, false);
                writeln!(out, "{}  {name}{me}", short_id(&d.node_id))?;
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
    /// This device is the one joining (it confirms first, before connecting).
    joining: bool,
}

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
            eprintln!("The inviting device will show a code too; it must be this one.");
            eprint!("Continue? [y/N] ");
        } else {
            eprint!("Does the joining device show exactly this code? [y/N] ");
        }
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES")
    }
}
