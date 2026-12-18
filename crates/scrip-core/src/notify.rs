//! Desktop notifications when a clip from another device lands on the clipboard.
//!
//! Only the incoming direction notifies: the title names the device the clip came from and the
//! body previews it (some text, a link's host, or a file's name), never more. Linux shows it
//! with `notify-send`, macOS with `osascript`. At most one notification appears per
//! [`NOTIFY_INTERVAL`], so a burst of clips does not stack up, and a missing or failing program
//! only loses the notification: the clip is already on the clipboard.
//!
//! The setting is per device and on by default; `scrip clipboard notify off` makes arrivals
//! quiet. The decision of when to notify ([`arrival`]) is pure, so the rate limit can be tested
//! without a desktop.

use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::error::{CoreError, Result};
use crate::model::{Item, ItemKind};

/// The least time between two notifications.
pub const NOTIFY_INTERVAL: Duration = Duration::from_secs(2);
/// How long the notification program may take before it is given up on.
pub const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest preview, in characters.
pub const PREVIEW_CHARS: usize = 80;

/// The notification title for a clip from `device`.
pub fn title(device: &str) -> String {
    format!("Clip from {} · ready to paste", one_line(device, 60))
}

/// A short one-line preview of `item`: some of its text, a link's host, or a file's name.
pub fn preview(item: &Item) -> String {
    let content = item.content.as_ref();
    match item.kind {
        ItemKind::Link => {
            let raw = content
                .and_then(|c| c.raw_url.as_deref())
                .unwrap_or_default();
            host_of(raw).unwrap_or_else(|| text_preview(raw))
        }
        ItemKind::File => content
            .and_then(|c| c.title.as_deref())
            .map(text_preview)
            .filter(|shown| !shown.is_empty())
            .unwrap_or_else(|| "a file".to_owned()),
        ItemKind::Text => {
            let text = content
                .and_then(|c| c.inline_text.as_deref())
                .unwrap_or_default();
            text_preview(text)
        }
    }
}

/// The notification for a clip that was just written, if announcements are on and the last one
/// was long enough ago. Remembering the time is part of the answer: a caller that gets `Some`
/// has used up the interval.
pub fn arrival(
    item: &Item,
    enabled: bool,
    gate: &mut Gate,
    now: Instant,
) -> Option<(String, String)> {
    if !enabled || !gate.allow(now) {
        return None;
    }
    Some((title(&item.author), preview(item)))
}

/// The host of a link, without a leading `www.`.
fn host_of(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.trim_start_matches("www.").to_owned();
    if host.is_empty() { None } else { Some(host) }
}

/// `text` on one line, without control characters and shortened to [`PREVIEW_CHARS`].
fn text_preview(text: &str) -> String {
    let flat = flatten(text);
    let mut chars = flat.chars();
    let short: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

/// `text` truncated to `max` characters after folding it onto one line.
fn one_line(text: &str, max: usize) -> String {
    flatten(text).chars().take(max).collect()
}

/// `text` with control characters and line breaks folded into single spaces.
fn flatten(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Remembers the last notification, so a burst of clips becomes one.
#[derive(Debug, Default)]
pub struct Gate {
    last: Option<Instant>,
}

impl Gate {
    /// Whether a notification may be shown at `now`; if so, remembers it.
    pub fn allow(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|at| now.saturating_duration_since(at) < NOTIFY_INTERVAL)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// An AppleScript string literal for `text`: backslashes and quotes are escaped, so a clip can
/// never end the literal early and add its own script.
pub fn apple_script_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// The `osascript` script that shows `body` under `title`.
pub fn osascript_script(title: &str, body: &str) -> String {
    format!(
        "display notification {} with title {}",
        apple_script_literal(body),
        apple_script_literal(title)
    )
}

/// Shows a desktop notification.
pub trait Notifier {
    /// Shows `body` under `title`; an error means nothing was shown.
    fn notify(&self, title: &str, body: &str) -> impl Future<Output = Result<()>> + Send;
}

/// This desktop's notification program (`notify-send` on Linux, `osascript` on macOS).
#[derive(Debug)]
pub struct SystemNotifier {
    /// `None` when the program is not installed; [`Notifier::notify`] then fails quietly.
    program: Option<PathBuf>,
}

impl SystemNotifier {
    /// Finds the notification program on `PATH`.
    pub fn detect() -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let name = if cfg!(target_os = "macos") {
            "osascript"
        } else {
            "notify-send"
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let name = "";
        Self {
            program: if name.is_empty() {
                None
            } else {
                crate::clipboard::find_executable(name)
            },
        }
    }
}

impl Notifier for SystemNotifier {
    async fn notify(&self, title: &str, body: &str) -> Result<()> {
        use std::process::Stdio;

        let program = self.program.as_ref().ok_or_else(|| {
            CoreError::Invalid("no desktop notification program found (install notify-send)".into())
        })?;
        let mut command = tokio::process::Command::new(program);
        #[cfg(target_os = "linux")]
        command.args(["--app-name", "Scrip", title, body]);
        #[cfg(target_os = "macos")]
        {
            let script = osascript_script(title, body);
            command.args(["-e", script.as_str()]);
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (title, body);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| CoreError::Invalid(format!("cannot run {}: {e}", program.display())))?;
        match tokio::time::timeout(NOTIFY_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(CoreError::Invalid(format!(
                "{} exited with {status}",
                program.display()
            ))),
            Ok(Err(e)) => Err(CoreError::Io(e)),
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                Err(CoreError::Invalid(format!(
                    "{} did not exit in time",
                    program.display()
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ItemContent, ItemStatus};

    fn item(kind: ItemKind, content: ItemContent) -> Item {
        Item {
            id: "abcd".into(),
            kind,
            created_at_ms: 1,
            author: "phone".into(),
            status: ItemStatus::Active,
            pinned: false,
            expires_at_ms: i64::MAX,
            content: Some(content),
        }
    }

    #[test]
    fn the_title_names_the_device_and_says_what_to_do() {
        assert_eq!(title("phone"), "Clip from phone · ready to paste");
        // A device name arrives from another device: it cannot add lines to the title.
        assert_eq!(
            title("bad\n\u{1b}[2Jname"),
            "Clip from bad [2Jname · ready to paste"
        );
    }

    #[test]
    fn text_previews_are_one_short_line() {
        let text = item(
            ItemKind::Text,
            ItemContent {
                inline_text: Some("  hello\n\tthere  \u{1b}[2Jworld ".into()),
                ..Default::default()
            },
        );
        assert_eq!(preview(&text), "hello there [2Jworld");

        let long = item(
            ItemKind::Text,
            ItemContent {
                inline_text: Some("x".repeat(PREVIEW_CHARS + 10)),
                ..Default::default()
            },
        );
        let shown = preview(&long);
        assert_eq!(shown.chars().count(), PREVIEW_CHARS + 1);
        assert!(shown.ends_with('…'));

        let empty = item(ItemKind::Text, ItemContent::default());
        assert_eq!(preview(&empty), "");
    }

    #[test]
    fn a_link_previews_its_host_and_a_file_its_name() {
        let link = item(
            ItemKind::Link,
            ItemContent {
                raw_url: Some("https://www.example.com/a/b?utm_source=x".into()),
                ..Default::default()
            },
        );
        assert_eq!(preview(&link), "example.com");
        let unparsable = item(
            ItemKind::Link,
            ItemContent {
                raw_url: Some("not a url".into()),
                ..Default::default()
            },
        );
        assert_eq!(preview(&unparsable), "not a url");

        let file = item(
            ItemKind::File,
            ItemContent {
                title: Some("copied-20261217-123456.png".into()),
                mime: Some("image/png".into()),
                ..Default::default()
            },
        );
        assert_eq!(preview(&file), "copied-20261217-123456.png");
        let unnamed = item(ItemKind::File, ItemContent::default());
        assert_eq!(preview(&unnamed), "a file");
    }

    #[test]
    fn notifications_are_limited_to_one_every_two_seconds() {
        let now = Instant::now();
        let mut gate = Gate::default();
        assert!(gate.allow(now));
        assert!(!gate.allow(now + NOTIFY_INTERVAL - Duration::from_millis(1)));
        assert!(gate.allow(now + NOTIFY_INTERVAL));

        let clip = item(
            ItemKind::Text,
            ItemContent {
                inline_text: Some("hi".into()),
                ..Default::default()
            },
        );
        let mut gate = Gate::default();
        assert_eq!(
            arrival(&clip, false, &mut gate, now),
            None,
            "notifications are off"
        );
        let first = arrival(&clip, true, &mut gate, now);
        assert_eq!(
            first,
            Some(("Clip from phone · ready to paste".into(), "hi".into()))
        );
        // The first one used up the interval, so a burst adds nothing.
        assert_eq!(
            arrival(&clip, true, &mut gate, now + Duration::from_secs(1)),
            None
        );
        assert!(arrival(&clip, true, &mut gate, now + NOTIFY_INTERVAL).is_some());
    }

    #[test]
    fn osascript_strings_cannot_break_out_of_the_literal() {
        assert_eq!(apple_script_literal("plain"), "\"plain\"");
        assert_eq!(
            apple_script_literal("a \"quote\" and a \\ slash"),
            "\"a \\\"quote\\\" and a \\\\ slash\""
        );
        assert_eq!(
            apple_script_literal("line\nbreak\ttab\rcr"),
            "\"line\\nbreak\\ttab\\rcr\""
        );
        assert_eq!(
            osascript_script("Clip from phone · ready to paste", "say \"hi\""),
            "display notification \"say \\\"hi\\\"\" with title \
             \"Clip from phone · ready to paste\""
        );
    }
}
