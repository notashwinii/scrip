//! "Share to Scrip": what other apps hand over through the system share sheet (Android's
//! `ACTION_SEND` and `ACTION_SEND_MULTIPLE`), turned into clips and files.
//!
//! The native side only collects what arrived ([`SharedEntry`]: text, or a stream URI with the
//! name, size and type its provider reports). Everything that decides what becomes of it is
//! here, in plain Rust that runs on any host: [`plan`] checks each entry (count, size, where a
//! stream comes from) and names files safely, and [`route`] adds the result through
//! [`Scrip`]. Streams are opened through a [`StreamOpener`] (the content resolver on Android,
//! a temp directory in tests), never by path.
//!
//! A stream is accepted only as a `content://` URI from another app's provider: a `file://`
//! URI, or one from this app's own provider, could make Scrip read its own private files (its
//! keys and database) and send them to every device in the mesh.

use std::sync::Arc;

use scrip_core::files::{MAX_FILE_SIZE, format_size, sanitize_file_name};
use scrip_core::model::MAX_INLINE_TEXT;
use serde::Deserialize;

use crate::backend::FileSource;
use crate::commands::Scrip;
use crate::view::ItemView;

/// Most entries taken from one share; the rest are reported as not saved.
pub const MAX_SHARED_ENTRIES: usize = 100;
/// Longest shared text kept (a longer clip than [`MAX_INLINE_TEXT`] is saved as a text file).
pub const MAX_SHARED_TEXT: usize = 1024 * 1024;
/// Name of a text file made from a long shared text.
pub const LONG_TEXT_NAME: &str = "shared.txt";
/// Base name of a shared file whose provider gave no usable name.
const FALLBACK_STEM: &str = "shared";

/// One thing another app shared, as the native side received it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SharedEntry {
    /// Text (or a link: a lone http(s) URL is saved as one).
    Text { text: String },
    /// A stream to read through the content resolver; `name`, `size` and `mime` are what its
    /// provider claims and are not trusted.
    Stream {
        uri: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        size: Option<u64>,
        #[serde(default)]
        mime: Option<String>,
    },
}

/// Everything waiting since the last time the native side was asked.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct SharedBatch {
    #[serde(default)]
    pub entries: Vec<SharedEntry>,
}

/// What to do with one shared entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareAction {
    /// Add as a clip (the core makes a lone http(s) URL a link).
    Text(String),
    /// Text too long for a clip, kept as a text file.
    TextFile { name: String, text: String },
    /// Read the stream at `uri` into a file item called `name`.
    File {
        uri: String,
        name: String,
        /// What the provider claims (shown when asking; the limit is enforced while reading).
        size: Option<u64>,
    },
    /// Not saved, and why (shown to the person).
    Refuse(String),
}

/// Decides what becomes of each entry of a share. `own_package` is this app's id: streams from
/// its own content providers are refused (see the module docs).
pub fn plan(entries: Vec<SharedEntry>, own_package: &str) -> Vec<ShareAction> {
    let total = entries.len();
    let mut actions: Vec<ShareAction> = entries
        .into_iter()
        .take(MAX_SHARED_ENTRIES)
        .filter_map(|entry| plan_one(entry, own_package))
        .collect();
    if total > MAX_SHARED_ENTRIES {
        actions.push(ShareAction::Refuse(format!(
            "only {MAX_SHARED_ENTRIES} items are taken from one share; {} were left out",
            total - MAX_SHARED_ENTRIES
        )));
    }
    actions
}

fn plan_one(entry: SharedEntry, own_package: &str) -> Option<ShareAction> {
    match entry {
        SharedEntry::Text { text } => {
            if text.trim().is_empty() {
                return None;
            }
            Some(if text.len() > MAX_SHARED_TEXT {
                ShareAction::Refuse(format!(
                    "the shared text is longer than {}",
                    format_size(MAX_SHARED_TEXT as u64)
                ))
            } else if text.len() > MAX_INLINE_TEXT {
                ShareAction::TextFile {
                    name: LONG_TEXT_NAME.to_owned(),
                    text,
                }
            } else {
                ShareAction::Text(text)
            })
        }
        SharedEntry::Stream {
            uri,
            name,
            size,
            mime,
        } => {
            let name = shared_file_name(name.as_deref(), mime.as_deref());
            if let Err(why) = check_stream_uri(&uri, own_package) {
                return Some(ShareAction::Refuse(format!("{name}: {why}")));
            }
            if let Some(size) = size
                && size > MAX_FILE_SIZE
            {
                return Some(ShareAction::Refuse(format!(
                    "{name} is larger than the {} limit",
                    format_size(MAX_FILE_SIZE)
                )));
            }
            Some(ShareAction::File { uri, name, size })
        }
    }
}

/// Accepts only `content://` URIs from another app's provider.
///
/// The authority must be a plain provider name (letters, digits, `.`, `_`, `-`): Android
/// percent-decodes authorities and strips a `user@` prefix before finding the provider, so an
/// encoded (`scrip%2Efileprovider`), prefixed (`0@…`) or port-carrying form could otherwise
/// name this app's own provider while passing the comparison below.
pub fn check_stream_uri(uri: &str, own_package: &str) -> Result<(), String> {
    let parsed = url::Url::parse(uri).map_err(|_| "not a shareable address".to_owned())?;
    if parsed.scheme() != "content" {
        return Err(format!(
            "{}: addresses are not accepted, only shared content",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return Err("the shared content names its provider oddly".to_owned());
    }
    let authority = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "the shared content has no provider".to_owned())?
        .to_ascii_lowercase();
    if !authority
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("the shared content names its provider oddly".to_owned());
    }
    let authority = authority.trim_end_matches('.');
    let own = own_package.to_ascii_lowercase();
    if authority == own || authority.starts_with(&format!("{own}.")) {
        return Err("Scrip does not share its own files with itself".to_owned());
    }
    Ok(())
}

/// A safe file name for a shared stream: the provider's display name made safe (no separators,
/// controls, hidden-file dots or over-long names), given an extension from its type if it has
/// none.
pub fn shared_file_name(name: Option<&str>, mime: Option<&str>) -> String {
    let given = name.map(str::trim).filter(|n| !n.is_empty());
    let base = sanitize_file_name(given.unwrap_or(FALLBACK_STEM));
    let has_extension = base
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty());
    match mime.and_then(extension_for) {
        Some(ext) if !has_extension => sanitize_file_name(&format!("{base}.{ext}")),
        _ => base,
    }
}

/// A file extension for common MIME types (parameters such as `; charset=…` ignored).
pub fn extension_for(mime: &str) -> Option<&'static str> {
    let essence = mime.split(';').next()?.trim().to_ascii_lowercase();
    let ext = match essence.as_str() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/avif" => "avif",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "text/html" => "html",
        "application/json" => "json",
        "application/zip" => "zip",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        _ => return None,
    };
    Some(ext)
}

/// Opens a shared stream for reading.
pub trait StreamOpener: Send + Sync {
    fn open(&self, uri: &str) -> std::io::Result<std::fs::File>;
}

/// What a share achieved.
#[derive(Debug, Default)]
pub struct ShareReport {
    pub saved: Vec<ItemView>,
    /// Why each entry that was not saved was not.
    pub failed: Vec<String>,
}

impl ShareReport {
    /// The one line shown to the person (a toast on Android); `None` when nothing was shared.
    pub fn summary(&self) -> Option<String> {
        summary_line(self.saved.len(), &self.failed)
    }
}

/// The toast for `saved` items saved and `failed` reasons for the rest.
pub fn summary_line(saved: usize, failed: &[String]) -> Option<String> {
    let first = failed.first().map_or("", String::as_str);
    match (saved, failed.len()) {
        (0, 0) => None,
        (1, 0) => Some("Saved to Scrip".to_owned()),
        (n, 0) => Some(format!("Saved {n} items to Scrip")),
        (0, _) => Some(format!("Not saved: {first}")),
        (n, f) => Some(format!("Saved {n} of {} to Scrip. {first}", n + f)),
    }
}

/// Carries out `actions` against `scrip`, one at a time, opening streams through `opener` on a
/// blocking thread (the content resolver may be slow, and on Android calls into Java).
pub async fn route(
    scrip: &Scrip,
    actions: Vec<ShareAction>,
    opener: Arc<dyn StreamOpener>,
) -> ShareReport {
    let mut report = ShareReport::default();
    for action in actions {
        let added = match action {
            ShareAction::Text(text) => scrip.add_text(text).await.map_err(|e| e.message),
            ShareAction::TextFile { name, text } => scrip
                .add_stream(&name, FileSource::Bytes(text.into_bytes()))
                .await
                .map_err(|e| e.message),
            ShareAction::File { uri, name, .. } => {
                let opener = opener.clone();
                let opened = tokio::task::spawn_blocking(move || opener.open(&uri)).await;
                match opened {
                    Ok(Ok(file)) => scrip
                        .add_stream(&name, FileSource::File(file))
                        .await
                        .map_err(|e| format!("{name}: {}", e.message)),
                    Ok(Err(e)) => Err(format!("{name} could not be read: {e}")),
                    Err(e) => Err(format!("{name} could not be read: {e}")),
                }
            }
            ShareAction::Refuse(why) => Err(why),
        };
        match added {
            Ok(item) => report.saved.push(item),
            Err(why) => {
                tracing::warn!(reason = %why, "a shared item was not saved");
                report.failed.push(why);
            }
        }
    }
    report
}

/// Most items listed one by one when asking; the rest are counted.
pub const MAX_LISTED: usize = 10;
/// Longest text preview shown when asking, in characters.
pub const PREVIEW_CHARS: usize = 80;

/// The question put to the person before anything shared is saved, listing exactly what
/// [`confirm_and_route`] will save: a preview of each text (cleaned and cut short), each file's
/// name and claimed size, the count and the total. `None` when nothing could be saved (only
/// refusals), so there is nothing to ask.
pub fn confirmation_text(actions: &[ShareAction]) -> Option<String> {
    let mut lines = Vec::new();
    let (mut count, mut total, mut unknown) = (0usize, 0u64, false);
    for action in actions {
        let line = match action {
            ShareAction::Text(text) => {
                total += text.len() as u64;
                format!("• Text: “{}”", preview(text))
            }
            ShareAction::TextFile { name, text } => {
                total += text.len() as u64;
                format!(
                    "• Text, as file {name} ({}): “{}”",
                    format_size(text.len() as u64),
                    preview(text)
                )
            }
            ShareAction::File { name, size, .. } => {
                let size = match size {
                    Some(size) => {
                        total += size;
                        format_size(*size)
                    }
                    None => {
                        unknown = true;
                        "size unknown".to_owned()
                    }
                };
                format!("• File: {} ({size})", preview(name))
            }
            ShareAction::Refuse(_) => continue,
        };
        count += 1;
        if lines.len() < MAX_LISTED {
            lines.push(line);
        }
    }
    if count == 0 {
        return None;
    }
    if count > MAX_LISTED {
        lines.push(format!("…and {} more", count - MAX_LISTED));
    }
    let refused = actions
        .iter()
        .filter(|a| matches!(a, ShareAction::Refuse(_)))
        .count();
    let items = if count == 1 {
        "1 item".to_owned()
    } else {
        format!("{count} items")
    };
    let mut text = format!(
        "Another app shared this with Scrip. Save it? It will sync to every device in your \
         mesh.\n\n{}\n\n{items}, {}{}",
        lines.join("\n"),
        format_size(total),
        if unknown {
            " plus files of unknown size"
        } else {
            ""
        }
    );
    if refused > 0 {
        text.push_str(&format!("\n{refused} other item(s) cannot be saved."));
    }
    Some(text)
}

/// One line of untrusted text, safe to show: controls, direction marks and invisible
/// characters become spaces, runs of whitespace one space, and it is cut to
/// [`PREVIEW_CHARS`] characters.
pub fn preview(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if crate::commands::is_deceptive(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let words = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() > PREVIEW_CHARS {
        let cut: String = words.chars().take(PREVIEW_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        words
    }
}

/// Asks the person (through `confirm`, a system dialog in the app that script in the window
/// cannot answer) before saving anything shared. On "Save to Scrip" the planned actions are
/// routed exactly as listed; on "Cancel" nothing is read or saved. Returns `None` when the
/// person cancelled, else what was saved (refusals only: nothing is asked).
pub async fn confirm_and_route<F, Fut>(
    scrip: &Scrip,
    actions: Vec<ShareAction>,
    opener: Arc<dyn StreamOpener>,
    confirm: F,
) -> Option<ShareReport>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if let Some(question) = confirmation_text(&actions)
        && !confirm(question).await
    {
        return None;
    }
    Some(route(scrip, actions, opener).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = "com.ashwini.scrip";

    fn stream(uri: &str, name: Option<&str>, size: Option<u64>, mime: Option<&str>) -> SharedEntry {
        SharedEntry::Stream {
            uri: uri.into(),
            name: name.map(Into::into),
            size,
            mime: mime.map(Into::into),
        }
    }

    #[test]
    fn the_native_payload_parses() -> Result<(), serde_json::Error> {
        let batch: SharedBatch = serde_json::from_str(
            r#"{"entries":[
                {"kind":"text","text":"https://example.com/a"},
                {"kind":"stream","uri":"content://media/external/images/1","name":"IMG_1.jpg","size":42,"mime":"image/jpeg"},
                {"kind":"stream","uri":"content://x/y"}
            ]}"#,
        )?;
        assert_eq!(
            batch.entries,
            vec![
                SharedEntry::Text {
                    text: "https://example.com/a".into()
                },
                stream(
                    "content://media/external/images/1",
                    Some("IMG_1.jpg"),
                    Some(42),
                    Some("image/jpeg")
                ),
                stream("content://x/y", None, None, None),
            ]
        );
        let empty: SharedBatch = serde_json::from_str("{}")?;
        assert!(empty.entries.is_empty());
        assert!(serde_json::from_str::<SharedBatch>(r#"{"entries":[{"kind":"blob"}]}"#).is_err());
        Ok(())
    }

    #[test]
    fn text_and_links_become_clips_and_blank_text_is_dropped() {
        let actions = plan(
            vec![
                SharedEntry::Text {
                    text: "https://example.com/?utm_source=x".into(),
                },
                SharedEntry::Text {
                    text: "  a note  ".into(),
                },
                SharedEntry::Text {
                    text: " \n\t ".into(),
                },
            ],
            OWN,
        );
        assert_eq!(
            actions,
            vec![
                ShareAction::Text("https://example.com/?utm_source=x".into()),
                ShareAction::Text("  a note  ".into()),
            ]
        );
    }

    #[test]
    fn long_text_becomes_a_file_and_huge_text_is_refused() {
        let long = "x".repeat(MAX_INLINE_TEXT + 1);
        let exact = "y".repeat(MAX_INLINE_TEXT);
        let huge = "z".repeat(MAX_SHARED_TEXT + 1);
        let actions = plan(
            vec![
                SharedEntry::Text { text: long.clone() },
                SharedEntry::Text {
                    text: exact.clone(),
                },
                SharedEntry::Text { text: huge },
            ],
            OWN,
        );
        assert_eq!(actions.len(), 3);
        assert_eq!(
            actions[0],
            ShareAction::TextFile {
                name: LONG_TEXT_NAME.into(),
                text: long
            }
        );
        assert_eq!(actions[1], ShareAction::Text(exact));
        assert!(matches!(&actions[2], ShareAction::Refuse(why) if why.contains("longer than")));
    }

    #[test]
    fn streams_must_be_content_from_another_app() {
        assert!(check_stream_uri("content://com.android.providers.media/x/1", OWN).is_ok());
        assert!(check_stream_uri("content://com.ashwini.scripted.files/1", OWN).is_ok());
        for bad in [
            "file:///data/data/com.ashwini.scrip/files/scrip/scrip.db",
            "content://com.ashwini.scrip.fileprovider/my_cache_images/x",
            "content://COM.ASHWINI.SCRIP/x",
            "content://com.ashwini.scrip%2Efileprovider/my_cache_images/x",
            "content://com%2Eashwini%2Escrip.fileprovider/x",
            "content://0@com.ashwini.scrip.fileprovider/x",
            "content://user:pw@com.android.providers.media/x",
            "content://com.ashwini.scrip.fileprovider:80/x",
            "content://com.ashwini.scrip./x",
            "content://com.ashwini.scrip.fileprovider./x",
            "content:///no-authority",
            "https://example.com/file.pdf",
            "not a uri",
            "",
        ] {
            assert!(check_stream_uri(bad, OWN).is_err(), "{bad}");
        }
        let actions = plan(
            vec![stream(
                "file:///data/data/com.ashwini.scrip/files/scrip/meta",
                Some("meta"),
                Some(10),
                None,
            )],
            OWN,
        );
        assert!(matches!(&actions[..], [ShareAction::Refuse(why)] if why.starts_with("meta:")));
    }

    #[test]
    fn oversized_streams_are_refused_before_reading() {
        let actions = plan(
            vec![
                stream(
                    "content://p/1",
                    Some("big.iso"),
                    Some(MAX_FILE_SIZE + 1),
                    None,
                ),
                stream("content://p/2", Some("ok.iso"), Some(MAX_FILE_SIZE), None),
                stream("content://p/3", Some("unknown.bin"), None, None),
            ],
            OWN,
        );
        assert!(
            matches!(&actions[0], ShareAction::Refuse(why) if why.starts_with("big.iso is larger"))
        );
        assert_eq!(
            actions[1],
            ShareAction::File {
                uri: "content://p/2".into(),
                name: "ok.iso".into(),
                size: Some(MAX_FILE_SIZE)
            }
        );
        assert_eq!(
            actions[2],
            ShareAction::File {
                uri: "content://p/3".into(),
                name: "unknown.bin".into(),
                size: None
            }
        );
    }

    #[test]
    fn the_question_lists_exactly_what_will_be_saved() -> Result<(), &'static str> {
        let actions = plan(
            vec![
                SharedEntry::Text {
                    text: "line one\nline\u{202E} two\u{1b}[2J".into(),
                },
                stream("content://p/1", Some("IMG_1.jpg"), Some(2048), None),
                stream("content://p/2", Some("clip"), None, Some("video/mp4")),
                stream("file:///etc/passwd", Some("passwd"), None, None),
            ],
            OWN,
        );
        let text = confirmation_text(&actions).ok_or("nothing to ask")?;
        assert!(text.contains("• Text: “line one line two [2J”"), "{text}");
        assert!(text.contains("• File: IMG_1.jpg (2.0 KiB)"), "{text}");
        assert!(text.contains("• File: clip.mp4 (size unknown)"), "{text}");
        assert!(
            text.contains("3 items, 2.0 KiB plus files of unknown size"),
            "{text}"
        );
        assert!(text.contains("1 other item(s) cannot be saved"), "{text}");
        assert!(!text.contains("passwd"), "{text}");
        assert!(!text.chars().any(|c| c == '\u{202E}' || c == '\u{1b}'));
        // Only refusals: nothing to ask.
        let refused = plan(vec![stream("file:///x", None, None, None)], OWN);
        assert_eq!(confirmation_text(&refused), None);
        Ok(())
    }

    #[test]
    fn long_shares_are_summarised() -> Result<(), &'static str> {
        let entries = (0..MAX_LISTED + 5)
            .map(|i| SharedEntry::Text {
                text: format!("clip {i} {}", "word ".repeat(40)),
            })
            .collect();
        let text = confirmation_text(&plan(entries, OWN)).ok_or("nothing to ask")?;
        assert_eq!(text.matches("• Text").count(), MAX_LISTED);
        assert!(text.contains("…and 5 more"), "{text}");
        assert!(text.contains(&format!("{} items", MAX_LISTED + 5)));
        let long = preview(&"é".repeat(500));
        assert_eq!(long.chars().count(), PREVIEW_CHARS);
        assert!(long.ends_with('…'));
        Ok(())
    }

    #[test]
    fn a_share_takes_at_most_the_limit() {
        let entries = (0..MAX_SHARED_ENTRIES + 3)
            .map(|i| SharedEntry::Text {
                text: format!("clip {i}"),
            })
            .collect();
        let actions = plan(entries, OWN);
        assert_eq!(actions.len(), MAX_SHARED_ENTRIES + 1);
        assert!(
            matches!(actions.last(), Some(ShareAction::Refuse(why)) if why.contains("3 were left out"))
        );
    }

    #[test]
    fn shared_names_are_made_safe() {
        assert_eq!(
            shared_file_name(Some("IMG_2024.jpg"), Some("image/jpeg")),
            "IMG_2024.jpg"
        );
        assert_eq!(
            shared_file_name(Some("photo"), Some("image/png")),
            "photo.png"
        );
        assert_eq!(
            shared_file_name(None, Some("application/pdf")),
            "shared.pdf"
        );
        assert_eq!(shared_file_name(Some("   "), None), "shared");
        assert_eq!(
            shared_file_name(Some("../../shared_prefs/keys.xml"), None),
            "_.._shared_prefs_keys.xml"
        );
        assert_eq!(shared_file_name(Some(".hidden"), None), "hidden");
        assert_eq!(
            shared_file_name(Some("a\u{202E}gpj.exe"), None),
            "a_gpj.exe"
        );
        assert_eq!(
            shared_file_name(Some("notes"), Some("text/plain; charset=utf-8")),
            "notes.txt"
        );
        assert_eq!(
            shared_file_name(Some("data"), Some("application/x-unknown")),
            "data"
        );
        let long = shared_file_name(Some(&"n".repeat(1000)), Some("image/png"));
        assert!(
            long.len() <= scrip_core::files::MAX_FILE_NAME,
            "{}",
            long.len()
        );
    }

    #[test]
    fn summaries_say_what_happened() {
        assert_eq!(ShareReport::default().summary(), None);
        assert_eq!(summary_line(1, &[]).as_deref(), Some("Saved to Scrip"));
        assert_eq!(
            summary_line(2, &[]).as_deref(),
            Some("Saved 2 items to Scrip")
        );
        let failed = vec!["big.iso is larger than the 1.0 GiB limit".to_owned()];
        assert_eq!(
            summary_line(2, &failed).as_deref(),
            Some("Saved 2 of 3 to Scrip. big.iso is larger than the 1.0 GiB limit")
        );
        assert_eq!(
            summary_line(0, &failed).as_deref(),
            Some("Not saved: big.iso is larger than the 1.0 GiB limit")
        );
    }
}
