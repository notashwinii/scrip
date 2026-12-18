//! What the frontend receives: flat, camelCase shapes made from the service's responses.
//!
//! Everything here is display data from other devices too, so the frontend must treat every
//! string as untrusted text (it renders them as text nodes, never as markup).

use serde::Serialize;

use scrip_core::service::{DeviceView, SpoolOutcome, Status, SyncOutcome};
use scrip_core::{Item, ItemKind, clean_tracking_url};

/// One feed entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemView {
    pub id: String,
    pub kind: ItemKind,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    /// The creating device's name (untrusted).
    pub author: String,
    pub pinned: bool,
    /// The content has not reached this device yet.
    pub pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<FileView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkView {
    /// The URL with tracking parameters removed (what Open and Copy use).
    pub url: String,
    /// The URL exactly as it was added.
    pub raw_url: String,
    pub domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileView {
    pub name: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// The bytes are on this device (else Save downloads them first).
    pub downloaded: bool,
}

impl ItemView {
    /// `downloaded` says whether a file item's bytes are here.
    pub fn from_item(item: &Item, downloaded: bool) -> Self {
        let content = item.content.as_ref();
        let mut view = Self {
            id: item.id.clone(),
            kind: item.kind,
            created_at_ms: item.created_at_ms,
            expires_at_ms: item.expires_at_ms,
            author: item.author.clone(),
            pinned: item.pinned,
            pending: true,
            text: None,
            link: None,
            file: None,
        };
        let Some(c) = content else {
            return view;
        };
        match item.kind {
            ItemKind::Text => {
                view.text = c.inline_text.clone();
            }
            ItemKind::Link => {
                view.link = c
                    .raw_url
                    .as_deref()
                    .map(|raw| link_view(raw, c.title.clone()));
            }
            ItemKind::File => {
                view.file = c.blob.as_ref().map(|blob| FileView {
                    // Shown and suggested for saving exactly as it will be written: no
                    // separators, controls or direction overrides from another device.
                    name: scrip_core::files::sanitize_file_name(
                        c.title.as_deref().unwrap_or("file"),
                    ),
                    size: blob.size,
                    mime: c.mime.clone(),
                    downloaded,
                });
            }
        }
        view.pending = view.text.is_none() && view.link.is_none() && view.file.is_none();
        view
    }
}

fn link_view(raw: &str, title: Option<String>) -> LinkView {
    let url = clean_tracking_url(raw).map_or_else(|| raw.to_owned(), |c| c.cleaned);
    let domain = url::Url::parse(&url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_start_matches("www.").to_owned())
        })
        .unwrap_or_default();
    LinkView {
        url,
        raw_url: raw.to_owned(),
        domain,
        title,
    }
}

/// This device and its mesh.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusView {
    pub node_id: String,
    pub device_name: String,
    pub paired: bool,
    /// Devices in the mesh, this one included.
    pub devices: usize,
    pub items: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spool_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spool_last: Option<SpoolView>,
    /// A removal was contested and the person has not dismissed the warning yet.
    pub removal_conflict: bool,
}

impl From<Status> for StatusView {
    fn from(s: Status) -> Self {
        Self {
            node_id: s.node_id,
            device_name: s.name,
            paired: s.paired,
            devices: s.devices,
            items: s.items,
            spool_url: s.spool,
            spool_last: s.spool_last.map(SpoolView::from),
            removal_conflict: s.removal_conflict,
        }
    }
}

/// Settings stored on this device only (shown by the phone app's settings dialog).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileSettingsView {
    /// Copy the newest clip from another device when the app opens.
    pub auto_copy_newest: bool,
    /// Add what was found on the clipboard as a clip when the app opens.
    pub auto_add_copied: bool,
    /// The phone this is (`android` or `ios`), so the dialog words its clipboard hints for it.
    pub platform: &'static str,
}

/// The last round with the mesh's spool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpoolView {
    pub at_ms: i64,
    pub sent: usize,
    pub applied: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<SpoolOutcome> for SpoolView {
    fn from(s: SpoolOutcome) -> Self {
        Self {
            at_ms: s.at_ms,
            sent: s.sent,
            applied: s.applied,
            error: s.error,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub node_id: String,
    pub name: String,
    pub this_device: bool,
}

impl From<DeviceView> for DeviceInfo {
    fn from(d: DeviceView) -> Self {
        Self {
            node_id: d.node_id,
            name: d.name,
            this_device: d.this_device,
        }
    }
}

/// The result of syncing now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncView {
    pub peers: Vec<PeerSync>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spool: Option<SpoolView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSync {
    pub node_id: String,
    pub name: String,
    pub reached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<SyncOutcome> for PeerSync {
    fn from(s: SyncOutcome) -> Self {
        Self {
            node_id: s.node_id,
            name: s.name,
            reached: s.error.is_none(),
            error: s.error,
        }
    }
}

/// An inviting device approved a joiner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteResult {
    pub peer_name: String,
}

/// This device joined a mesh.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinResult {
    /// `false` when the first sync did not finish (it continues in the background).
    pub synced: bool,
}

/// What a pairing session shows the person while it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PairingEvent {
    /// Always first: the session this channel belongs to, which `answer_pairing` and
    /// `cancel_pairing` must name.
    Started { session: String },
    /// The invite to show (text and QR) until a device uses it.
    Ticket { ticket: String },
    /// Compare this code with the other device's. With `native`, the person answers in a
    /// system dialog the app shows and `code` is empty (the dialog shows it); otherwise the
    /// window answers with `answer_pairing`.
    Confirm {
        peer_id: String,
        peer_name: String,
        code: String,
        native: bool,
    },
    /// The person approved here; this device is waiting for the other device's answer.
    Waiting { peer_name: String },
    /// The question ended before it was answered: stop showing it, and ignore a late answer.
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrip_core::{BlobRef, ItemContent, ItemStatus};

    fn item(kind: ItemKind, content: Option<ItemContent>) -> Item {
        Item {
            id: "0190a1b2-0000-7000-8000-0000deadbeef".into(),
            kind,
            created_at_ms: 1_000,
            author: "laptop".into(),
            status: ItemStatus::Active,
            pinned: true,
            expires_at_ms: 9_000,
            content,
        }
    }

    #[test]
    fn links_are_cleaned_and_keep_their_raw_form() {
        let raw = "https://www.example.com/a?utm_source=x&id=7&fbclid=abc";
        let view = ItemView::from_item(
            &item(
                ItemKind::Link,
                Some(ItemContent {
                    raw_url: Some(raw.into()),
                    ..ItemContent::default()
                }),
            ),
            false,
        );
        let link = view.link.as_ref();
        assert_eq!(
            link.map(|l| l.url.as_str()),
            Some("https://www.example.com/a?id=7")
        );
        assert_eq!(link.map(|l| l.raw_url.as_str()), Some(raw));
        assert_eq!(link.map(|l| l.domain.as_str()), Some("example.com"));
        assert!(!view.pending);
        assert!(view.pinned);
    }

    #[test]
    fn files_carry_name_size_and_whether_they_are_here() {
        let content = ItemContent {
            title: Some("notes.pdf".into()),
            mime: Some("application/pdf".into()),
            blob: Some(BlobRef {
                hash: "ab".repeat(32),
                size: 2048,
            }),
            ..ItemContent::default()
        };
        let view = ItemView::from_item(&item(ItemKind::File, Some(content)), true);
        assert_eq!(
            view.file,
            Some(FileView {
                name: "notes.pdf".into(),
                size: 2048,
                mime: Some("application/pdf".into()),
                downloaded: true,
            })
        );
    }

    #[test]
    fn file_names_are_shown_as_they_would_be_saved() {
        let content = ItemContent {
            title: Some("../../.bashrc\u{202e}fdp.exe\n".into()),
            blob: Some(BlobRef {
                hash: "ab".repeat(32),
                size: 1,
            }),
            ..ItemContent::default()
        };
        let view = ItemView::from_item(&item(ItemKind::File, Some(content)), true);
        let name = view.file.map(|f| f.name).unwrap_or_default();
        assert!(!name.contains('/'), "{name}");
        assert!(!name.contains('\u{202e}'), "{name}");
        assert!(!name.contains('\n'), "{name}");
        assert!(!name.starts_with('.'), "{name}");
    }

    #[test]
    fn missing_content_is_pending() {
        for kind in [ItemKind::Text, ItemKind::Link, ItemKind::File] {
            let view = ItemView::from_item(&item(kind, None), false);
            assert!(view.pending, "{kind:?}");
            // Content of the wrong shape (a file without its blob yet) is pending too.
            let view = ItemView::from_item(&item(kind, Some(ItemContent::default())), false);
            assert!(view.pending, "{kind:?}");
        }
    }

    #[test]
    fn views_serialize_as_camel_case_without_absent_fields() -> Result<(), serde_json::Error> {
        let view = ItemView::from_item(
            &item(
                ItemKind::Text,
                Some(ItemContent {
                    inline_text: Some("<b>hi</b>".into()),
                    ..ItemContent::default()
                }),
            ),
            false,
        );
        let json = serde_json::to_value(&view)?;
        assert_eq!(json["kind"], "text");
        assert_eq!(json["createdAtMs"], 1_000);
        assert_eq!(json["text"], "<b>hi</b>");
        assert!(json.get("link").is_none());
        let event = serde_json::to_value(PairingEvent::Confirm {
            peer_id: "ab".into(),
            peer_name: "phone".into(),
            code: "123-456".into(),
            native: true,
        })?;
        assert_eq!(
            event,
            serde_json::json!({"type": "confirm", "peerId": "ab", "peerName": "phone", "code": "123-456", "native": true})
        );
        let started = serde_json::to_value(PairingEvent::Started {
            session: "s1".into(),
        })?;
        assert_eq!(
            started,
            serde_json::json!({"type": "started", "session": "s1"})
        );
        let waiting = serde_json::to_value(PairingEvent::Waiting {
            peer_name: "phone".into(),
        })?;
        assert_eq!(
            waiting,
            serde_json::json!({"type": "waiting", "peerName": "phone"})
        );
        assert_eq!(
            serde_json::to_value(PairingEvent::Cancelled)?,
            serde_json::json!({"type": "cancelled"})
        );
        Ok(())
    }
}
