//! Shared pieces of the `scrip` CLI and the `scripd` daemon: where they keep their files and
//! how items are shown in a terminal.

use std::path::PathBuf;

use scrip_core::clipboard::ClipboardStatus;
use scrip_core::files::format_size;
use scrip_core::model::MAX_INLINE_TEXT;
use scrip_core::service::{SpoolOutcome, SyncOutcome};
use scrip_core::{Item, ItemKind};

/// Data directory: `$SCRIP_DATA_DIR`, else `$XDG_DATA_HOME/scrip`, else
/// `~/.local/share/scrip`.
pub fn default_data_dir() -> Option<PathBuf> {
    if let Some(dir) = env_path("SCRIP_DATA_DIR") {
        return Some(dir);
    }
    if let Some(dir) = env_path("XDG_DATA_HOME") {
        return Some(dir.join("scrip"));
    }
    env_path("HOME").map(|home| home.join(".local/share/scrip"))
}

/// Daemon socket: `$SCRIP_SOCKET`, else `$XDG_RUNTIME_DIR/scrip.sock`, else `scripd.sock` in
/// the default data directory.
pub fn default_socket() -> Option<PathBuf> {
    if let Some(path) = env_path("SCRIP_SOCKET") {
        return Some(path);
    }
    if let Some(dir) = env_path("XDG_RUNTIME_DIR") {
        return Some(dir.join("scrip.sock"));
    }
    default_data_dir().map(|dir| dir.join("scripd.sock"))
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// This machine's host name, for naming the device.
pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "this device".to_owned())
}

/// The short reference shown for an item (the end of its id, which `scrip` accepts back).
pub fn short_id(id: &str) -> &str {
    id.get(id.len().saturating_sub(8)..).unwrap_or(id)
}

/// The item's content as plain text: link URL, or text, or a placeholder.
pub fn content_text(item: &Item) -> Option<String> {
    let c = item.content.as_ref()?;
    match item.kind {
        ItemKind::Link => c.raw_url.clone(),
        _ => c.inline_text.clone().or_else(|| c.title.clone()),
    }
}

/// A file item's name and size, e.g. `photo.jpg (1.5 MiB)`.
pub fn file_label(item: &Item) -> Option<String> {
    let c = item.content.as_ref()?;
    let blob = c.blob.as_ref()?;
    let name = c.title.as_deref().unwrap_or("file");
    Some(format!(
        "{} ({})",
        one_line(name, 50),
        format_size(blob.size)
    ))
}

/// One feed line: `<ref>  <kind>  <age>  <preview>`, the preview on one line and truncated.
/// Files show their name and size.
pub fn feed_line(item: &Item, now_ms: i64) -> String {
    let preview = if item.kind == ItemKind::File {
        file_label(item)
    } else {
        content_text(item).map(|t| one_line(&t, 60))
    }
    .unwrap_or_else(|| "(content not here yet; run `scrip sync`)".to_owned());
    let pin = if item.pinned { " pinned" } else { "" };
    format!(
        "{}  {:<4}  {:>4}{pin}  {preview}",
        short_id(&item.id),
        item.kind.as_str(),
        age(now_ms.saturating_sub(item.created_at_ms)),
    )
}

/// What piped input becomes.
#[derive(Debug, PartialEq, Eq)]
pub enum Clip {
    /// Valid UTF-8 that fits a text clip.
    Text(String),
    /// Anything else, stored as a file: `name` is `clip.txt` for (long) text and `clip.bin`
    /// otherwise; `prefix` is what was already read.
    File { name: &'static str, prefix: Vec<u8> },
}

/// Classifies piped input from its first bytes. `prefix` holds up to `MAX_INLINE_TEXT + 1`
/// bytes and `complete` says whether that was all of it. Text that is valid UTF-8 and fits a
/// text clip ([`MAX_INLINE_TEXT`] bytes) stays text; binary data, or text too long to be a
/// clip, becomes a file.
pub fn classify_input(prefix: Vec<u8>, complete: bool) -> Clip {
    if complete && prefix.len() <= MAX_INLINE_TEXT {
        match String::from_utf8(prefix) {
            Ok(text) => return Clip::Text(text),
            Err(e) => {
                return Clip::File {
                    name: "clip.bin",
                    prefix: e.into_bytes(),
                };
            }
        }
    }
    // Cut mid-stream, a valid prefix may end inside a multi-byte character.
    let text = match std::str::from_utf8(&prefix) {
        Ok(_) => true,
        Err(e) => !complete && e.error_len().is_none(),
    };
    Clip::File {
        name: if text { "clip.txt" } else { "clip.bin" },
        prefix,
    }
}

/// Whether `c` could rewrite or disguise what a terminal shows: control characters (escape
/// sequences start with one) and bidirectional overrides.
fn is_unsafe_for_terminal(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
        )
}

/// Text from other devices made safe to print on a terminal: unsafe characters become `?`,
/// except newlines and tabs when `keep_lines` is set.
pub fn terminal_safe(text: &str, keep_lines: bool) -> String {
    text.chars()
        .map(|c| {
            if keep_lines && matches!(c, '\n' | '\t') {
                c
            } else if is_unsafe_for_terminal(c) {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// Collapses whitespace, neutralises terminal controls, and cuts to `max` characters.
pub fn one_line(text: &str, max: usize) -> String {
    let flat = terminal_safe(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        false,
    );
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// A compact age: `now`, `5m`, `3h`, `2d`.
pub fn age(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    match secs {
        0..60 => "now".to_owned(),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// One line per device synced.
pub fn sync_line(outcome: &SyncOutcome) -> String {
    let who = if outcome.name.is_empty() {
        short_id(&outcome.node_id).to_owned()
    } else {
        terminal_safe(&outcome.name, false)
    };
    match &outcome.error {
        None => format!(
            "{who}: synced ({} received, {} sent)",
            outcome.received, outcome.sent
        ),
        Some(e) => format!("{who}: not reached ({})", terminal_safe(e, false)),
    }
}

/// One line describing clipboard sync: `off`, `on`, or why it cannot run. Both directions are
/// covered: copies here become clips, and clips from other devices are pasted in.
pub fn clipboard_line(status: &ClipboardStatus) -> String {
    if status.active {
        return "clipboard sync is on (copies here become clips, and clips from other devices are \
                pasted in)"
            .to_owned();
    }
    if !status.enabled {
        return if status.supported {
            "clipboard sync is off".to_owned()
        } else {
            "clipboard sync is off (not supported on this platform)".to_owned()
        };
    }
    match &status.detail {
        Some(detail) => format!(
            "clipboard sync is unavailable: {}",
            terminal_safe(detail, false)
        ),
        None => "clipboard sync is on (starting)".to_owned(),
    }
}

/// One line describing a spool round, e.g. `spool: sent 1, applied 2`.
pub fn spool_line(outcome: &SpoolOutcome) -> String {
    let mut line = format!("spool: sent {}, applied {}", outcome.sent, outcome.applied);
    if outcome.rejected > 0 {
        line.push_str(&format!(", refused {}", outcome.rejected));
    }
    if outcome.failed > 0 {
        line.push_str(&format!(", {} failed (retrying)", outcome.failed));
    }
    if outcome.pending > 0 {
        line.push_str(&format!(
            ", {} waiting for earlier changes",
            outcome.pending
        ));
    }
    if let Some(e) = &outcome.error {
        line.push_str(&format!(" ({})", terminal_safe(e, false)));
    }
    line
}

/// Time left until `expires_at` (unix seconds) from `now`: `52m`, `3h 05m`, or `expired`.
pub fn remaining(now: u64, expires_at: u64) -> String {
    let secs = expires_at.saturating_sub(now);
    match secs {
        0 => "expired".to_owned(),
        1..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60),
    }
}

/// Modules of quiet zone around a terminal QR code.
const QR_QUIET: i32 = 2;

/// The `scrip://pair/…` deep link a phone's camera opens for `ticket`.
///
/// `ticket` may be the canonical link or just its base64url body. It is checked with the same
/// parser the app's deep-link handler uses, then returned in canonical form, so the QR code
/// always opens Scrip straight into the join form.
pub fn pair_link(ticket: &str) -> Result<String, String> {
    use scrip_proto::ticket::{PairingTicket, TICKET_PREFIX};
    let ticket = ticket.trim();
    let link = if ticket.starts_with(TICKET_PREFIX) {
        ticket.to_owned()
    } else {
        format!("{TICKET_PREFIX}{ticket}")
    };
    PairingTicket::decode(&link)
        .map_err(|e| e.to_string())?
        .encode()
        .map_err(|e| e.to_string())
}

/// `text` as a QR code for a terminal: two module rows per line, drawn with upper half blocks
/// whose foreground is the top module and background the bottom one, in explicit black and
/// white so it scans whatever the terminal's colours.
pub fn qr_lines(text: &str) -> Result<Vec<String>, String> {
    use qrcodegen::{QrCode, QrCodeEcc};
    let qr = QrCode::encode_text(text, QrCodeEcc::Low).map_err(|e| e.to_string())?;
    let size = qr.size();
    let dark = |x: i32, y: i32| qr.get_module(x, y);
    let mut lines = Vec::new();
    let mut y = -QR_QUIET;
    while y < size + QR_QUIET {
        let mut line = String::new();
        for x in -QR_QUIET..size + QR_QUIET {
            let fg = if dark(x, y) { 30 } else { 97 };
            let bg = if dark(x, y + 1) { 40 } else { 107 };
            line.push_str(&format!("\x1b[{fg};{bg}m\u{2580}"));
        }
        line.push_str("\x1b[0m");
        lines.push(line);
        y += 2;
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrip_core::{ItemContent, ItemStatus};

    fn item(kind: ItemKind, content: Option<ItemContent>) -> Item {
        Item {
            id: "0190a1b2-0000-7000-8000-0000deadbeef".into(),
            kind,
            created_at_ms: 1_000,
            author: "a".into(),
            status: ItemStatus::Active,
            pinned: false,
            expires_at_ms: i64::MAX,
            content,
        }
    }

    #[test]
    fn terminal_controls_are_neutralised() {
        let hostile = "ok\u{1b}[2J\u{1b}]0;pwned\u{7}\u{202E}gpj.exe\r";
        let safe = terminal_safe(hostile, true);
        assert!(!safe.chars().any(is_unsafe_for_terminal), "{safe:?}");
        assert!(safe.starts_with("ok?[2J"));
        assert_eq!(terminal_safe("a\nb\tc", true), "a\nb\tc");
        assert_eq!(terminal_safe("a\nb", false), "a?b");
        assert!(!one_line(hostile, 80).contains('\u{1b}'));
    }

    #[test]
    fn ages_are_compact() {
        assert_eq!(age(-5), "now");
        assert_eq!(age(59_999), "now");
        assert_eq!(age(60_000), "1m");
        assert_eq!(age(3_600_000), "1h");
        assert_eq!(age(2 * 86_400_000), "2d");
        // A forged timestamp from another device must not overflow.
        assert_eq!(
            age(1_800_000_000_000_i64.saturating_sub(i64::MIN)),
            "106751991167d"
        );
    }

    #[test]
    fn previews_are_one_short_line() {
        assert_eq!(one_line("a\n  b\tc", 10), "a b c");
        assert_eq!(one_line("abcdefghij", 5), "abcd…");
        assert_eq!(one_line("äöüßé", 5), "äöüßé");
    }

    #[test]
    fn feed_lines_show_ref_kind_and_content() {
        let text = item(
            ItemKind::Text,
            Some(ItemContent {
                inline_text: Some("hello\nworld".into()),
                ..ItemContent::default()
            }),
        );
        let line = feed_line(&text, 61_000);
        assert!(line.starts_with("deadbeef  text"), "{line}");
        assert!(line.ends_with("hello world"), "{line}");
        let link = item(
            ItemKind::Link,
            Some(ItemContent {
                raw_url: Some("https://example.com".into()),
                ..ItemContent::default()
            }),
        );
        assert_eq!(content_text(&link).as_deref(), Some("https://example.com"));
        assert!(feed_line(&item(ItemKind::Text, None), 0).contains("scrip sync"));
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn files_list_with_name_and_size() {
        let file = item(
            ItemKind::File,
            Some(ItemContent {
                title: Some("holiday\u{1b}[2J.jpg".into()),
                blob: Some(scrip_core::BlobRef {
                    hash: "ab".repeat(32),
                    size: 1536,
                }),
                ..ItemContent::default()
            }),
        );
        let line = feed_line(&file, 0);
        assert!(line.starts_with("deadbeef  file"), "{line}");
        assert!(line.ends_with("holiday?[2J.jpg (1.5 KiB)"), "{line}");
        assert!(feed_line(&item(ItemKind::File, None), 0).contains("scrip sync"));
    }

    #[test]
    fn piped_input_is_text_only_when_short_valid_utf8() {
        assert_eq!(
            classify_input(b"hello\n".to_vec(), true),
            Clip::Text("hello\n".into())
        );
        assert_eq!(classify_input(Vec::new(), true), Clip::Text(String::new()));
        let binary = vec![0xff, 0xfe, 0x00, 0x01];
        assert_eq!(
            classify_input(binary.clone(), true),
            Clip::File {
                name: "clip.bin",
                prefix: binary
            }
        );
        // Exactly at the cap is still text; one byte more is a file.
        let at_cap = "a".repeat(MAX_INLINE_TEXT);
        assert!(matches!(
            classify_input(at_cap.clone().into_bytes(), true),
            Clip::Text(_)
        ));
        let over = format!("{at_cap}a").into_bytes();
        assert!(matches!(
            classify_input(over, false),
            Clip::File {
                name: "clip.txt",
                ..
            }
        ));
        // Long text cut inside a multi-byte character is still text.
        let mut cut = "é".repeat(MAX_INLINE_TEXT / 2).into_bytes();
        cut.push(0xc3);
        assert!(matches!(
            classify_input(cut, false),
            Clip::File {
                name: "clip.txt",
                ..
            }
        ));
        // Long input with invalid bytes is binary.
        let mut bad = vec![b'a'; MAX_INLINE_TEXT];
        bad[10] = 0xff;
        assert!(matches!(
            classify_input(bad, false),
            Clip::File {
                name: "clip.bin",
                ..
            }
        ));
    }

    #[test]
    fn remaining_time_is_short_and_readable() {
        assert_eq!(remaining(100, 100), "expired");
        assert_eq!(remaining(200, 100), "expired");
        assert_eq!(remaining(100, 145), "45s");
        assert_eq!(remaining(0, 3599), "59m");
        assert_eq!(remaining(0, 3600), "1h 00m");
        assert_eq!(remaining(0, 86_400 - 60), "23h 59m");
    }

    #[test]
    fn invite_links_round_trip_through_the_ticket_parser() -> Result<(), String> {
        use scrip_proto::ticket::{PairingTicket, TICKET_PREFIX};
        let ticket = PairingTicket::new([7; 32], 1_000, vec![], None)
            .map_err(|e| e.to_string())?
            .encode()
            .map_err(|e| e.to_string())?;
        // The canonical link is returned unchanged, and a bare body gains its prefix.
        assert_eq!(pair_link(&ticket)?, ticket);
        let body = ticket.strip_prefix(TICKET_PREFIX).ok_or("missing prefix")?;
        assert_eq!(pair_link(body)?, ticket);
        assert_eq!(pair_link(&format!(" {ticket}\n"))?, ticket);
        // Anything the deep-link parser refuses is refused here too.
        assert!(pair_link("not a ticket").is_err());
        assert!(pair_link("scrip://pair/AAAA").is_err());
        Ok(())
    }

    #[test]
    fn qr_codes_are_half_block_rows_with_a_quiet_zone() -> Result<(), String> {
        let url = format!(
            "https://guest.example/#k={}&e=1800003600&s=https%3A%2F%2Fspool.example.com",
            "A".repeat(43)
        );
        let lines = qr_lines(&url)?;
        let size = qrcodegen::QrCode::encode_text(&url, qrcodegen::QrCodeEcc::Low)
            .map_err(|e| e.to_string())?
            .size();
        let span = usize::try_from(size + 2 * QR_QUIET).map_err(|e| e.to_string())?;
        assert_eq!(lines.len(), span.div_ceil(2));
        for line in &lines {
            assert_eq!(line.matches('\u{2580}').count(), span);
            assert!(line.ends_with("\x1b[0m"));
        }
        // The quiet zone is light: the first row is white on white.
        assert!(lines[0].starts_with("\x1b[97;107m"));
        assert!(qr_lines(&"x".repeat(10_000)).is_err());
        Ok(())
    }

    #[test]
    fn sync_lines_name_the_device_and_outcome() {
        let ok = SyncOutcome {
            node_id: "ab".repeat(32),
            name: "phone".into(),
            error: None,
            received: 2,
            sent: 1,
        };
        assert_eq!(sync_line(&ok), "phone: synced (2 received, 1 sent)");
        let down = SyncOutcome {
            name: String::new(),
            error: Some("peer unreachable".into()),
            ..ok
        };
        assert_eq!(sync_line(&down), "abababab: not reached (peer unreachable)");
    }

    #[test]
    fn clipboard_lines_say_what_is_happening() {
        let off = ClipboardStatus {
            enabled: false,
            supported: true,
            active: false,
            detail: None,
        };
        assert_eq!(clipboard_line(&off), "clipboard sync is off");
        let unsupported = ClipboardStatus {
            supported: false,
            ..off.clone()
        };
        assert!(clipboard_line(&unsupported).ends_with("(not supported on this platform)"));
        let on = ClipboardStatus {
            enabled: true,
            active: true,
            ..off.clone()
        };
        let on_line = clipboard_line(&on);
        assert!(on_line.starts_with("clipboard sync is on"));
        assert!(on_line.contains("pasted in"), "{on_line}");
        let starting = ClipboardStatus {
            enabled: true,
            ..off
        };
        assert_eq!(clipboard_line(&starting), "clipboard sync is on (starting)");
        let unavailable = ClipboardStatus {
            enabled: true,
            detail: Some("wl-paste is not installed\u{1b}[2J".into()),
            ..starting
        };
        let line = clipboard_line(&unavailable);
        assert!(line.starts_with("clipboard sync is unavailable: wl-paste"));
        assert!(!line.contains('\u{1b}'));
    }

    #[test]
    fn spool_lines_summarize_the_round() {
        let ok = SpoolOutcome {
            url: "https://spool.example".into(),
            sent: 1,
            applied: 2,
            ..SpoolOutcome::default()
        };
        assert_eq!(spool_line(&ok), "spool: sent 1, applied 2");
        let bad = SpoolOutcome {
            rejected: 1,
            failed: 2,
            pending: 3,
            error: Some("push: mailbox full\u{1b}[2J".into()),
            ..ok
        };
        let line = spool_line(&bad);
        assert!(
            line.starts_with("spool: sent 1, applied 2, refused 1, 2 failed (retrying), 3 waiting")
        );
        assert!(!line.contains('\u{1b}'));
    }
}
