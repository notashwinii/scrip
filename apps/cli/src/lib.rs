//! Shared pieces of the `scrip` CLI and the `scripd` daemon: where they keep their files and
//! how items are shown in a terminal.

use std::path::PathBuf;

use scrip_core::service::SyncOutcome;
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

/// One feed line: `<ref>  <kind>  <age>  <preview>`, the preview on one line and truncated.
pub fn feed_line(item: &Item, now_ms: i64) -> String {
    let preview = content_text(item).map_or_else(
        || "(content not here yet; run `scrip sync`)".to_owned(),
        |t| one_line(&t, 60),
    );
    let pin = if item.pinned { " pinned" } else { "" };
    format!(
        "{}  {:<4}  {:>4}{pin}  {preview}",
        short_id(&item.id),
        item.kind.as_str(),
        age(now_ms.saturating_sub(item.created_at_ms)),
    )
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
}
