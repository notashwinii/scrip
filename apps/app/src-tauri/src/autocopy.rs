//! Picking the clip to copy when the app opens on a phone.
//!
//! The decision is pure: a flag, this device's name, the last id copied this way, the feed and
//! which file clips are missing their bytes on this device. It never touches the clipboard or
//! the service, so every "copy this" and every "skip this" case is tested directly.
//! [`crate::mobile`] asks the service for the feed and does the copy.
//!
//! Text and links are copied as text, links with their tracking parameters removed. An image is
//! copied as its PNG/JPEG bytes when it is the newest clip, came from another device, is at most
//! [`MAX_IMAGE_BYTES`], and its bytes are here already: Scrip never waits for a download to put
//! something on the clipboard, and any other file is left alone.

use scrip_core::clipboard::image_too_large;
use scrip_core::{Item, ItemKind};

/// The clip chosen for the clipboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyChoice {
    /// Text, or a link without its tracking parameters, written as text.
    Text { id: String, text: String },
    /// An image file's bytes, written as an image. The bytes are read by the caller.
    Image { id: String, mime: String },
}

impl CopyChoice {
    /// The clip's id, so it is not copied again.
    pub fn id(&self) -> &str {
        match self {
            Self::Text { id, .. } | Self::Image { id, .. } => id,
        }
    }
}

/// The newest clip, when it is a text or link from another device and was not copied this way
/// before. An image from another device counts when it is small enough and its bytes are here
/// (`missing` lists file clips whose bytes are not). Any other file, or a clip authored here, as
/// the newest clip skips the whole open rather than falling back to an older clip: the person
/// expects the newest thing they received.
///
/// `items` may be in any order; the newest by `created_at_ms` wins (ties by id, so the choice is
/// stable).
pub fn choose(
    enabled: bool,
    this_device: &str,
    last_copied: Option<&str>,
    items: &[Item],
    missing: &[String],
) -> Option<CopyChoice> {
    if !enabled {
        return None;
    }
    let newest = items.iter().max_by(|a, b| {
        a.created_at_ms
            .cmp(&b.created_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    })?;
    if newest.author == this_device || last_copied == Some(newest.id.as_str()) {
        return None;
    }
    let content = newest.content.as_ref()?;
    match newest.kind {
        ItemKind::Text => {
            let text = content.inline_text.as_deref()?;
            if text.trim().is_empty() {
                return None;
            }
            Some(CopyChoice::Text {
                id: newest.id.clone(),
                text: text.to_owned(),
            })
        }
        ItemKind::Link => {
            let raw = content.raw_url.as_deref()?;
            let text = scrip_core::clean_tracking_url(raw)
                .map_or_else(|| raw.to_owned(), |clean| clean.cleaned);
            if text.trim().is_empty() {
                return None;
            }
            Some(CopyChoice::Text {
                id: newest.id.clone(),
                text,
            })
        }
        ItemKind::File => {
            let mime = content.mime.as_deref()?;
            if !is_image_mime(mime) {
                return None;
            }
            let blob = content.blob.as_ref()?;
            if image_too_large(blob.size) || missing.iter().any(|id| id == &newest.id) {
                return None;
            }
            Some(CopyChoice::Image {
                id: newest.id.clone(),
                mime: mime.to_owned(),
            })
        }
    }
}

/// Whether `mime` names an image (parameters such as `; charset=…` ignored).
fn is_image_mime(mime: &str) -> bool {
    mime.split(';')
        .next()
        .is_some_and(|essence| essence.trim().to_ascii_lowercase().starts_with("image/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrip_core::{BlobRef, ItemContent, ItemStatus};

    fn item(id: &str, kind: ItemKind, author: &str, created_at_ms: i64) -> Item {
        let content = match kind {
            ItemKind::Text => ItemContent {
                inline_text: Some(format!("{id} body")),
                ..Default::default()
            },
            ItemKind::Link => ItemContent {
                raw_url: Some(format!("https://example.com/{id}?utm_source=x")),
                inline_text: Some(format!("https://example.com/{id}")),
                ..Default::default()
            },
            ItemKind::File => ItemContent {
                title: Some("photo.png".into()),
                mime: Some("image/png".into()),
                blob: Some(BlobRef {
                    hash: format!("hash-{id}"),
                    size: 1_024,
                }),
                ..Default::default()
            },
        };
        Item {
            id: id.into(),
            kind,
            created_at_ms,
            author: author.into(),
            status: ItemStatus::Active,
            pinned: false,
            expires_at_ms: i64::MAX,
            content: Some(content),
        }
    }

    #[test]
    fn picks_the_newest_text_from_another_device() {
        let items = vec![
            item("newer", ItemKind::Text, "phone", 200),
            item("older", ItemKind::Text, "phone", 100),
        ];
        assert_eq!(
            choose(true, "laptop", None, &items, &[]),
            Some(CopyChoice::Text {
                id: "newer".into(),
                text: "newer body".into(),
            })
        );
    }

    #[test]
    fn skips_while_the_setting_is_off() {
        let items = vec![item("a", ItemKind::Text, "phone", 1)];
        assert_eq!(choose(false, "laptop", None, &items, &[]), None);
    }

    #[test]
    fn skips_the_newest_clip_when_this_device_authored_it() {
        let items = vec![
            item("mine", ItemKind::Text, "laptop", 200),
            item("theirs", ItemKind::Text, "phone", 100),
        ];
        assert_eq!(choose(true, "laptop", None, &items, &[]), None);
    }

    #[test]
    fn skips_a_file_that_is_not_an_image_as_the_newest_clip() {
        let mut pdf = item("report", ItemKind::File, "phone", 200);
        pdf.content = Some(ItemContent {
            title: Some("report.pdf".into()),
            mime: Some("application/pdf".into()),
            blob: Some(BlobRef {
                hash: "hash-report".into(),
                size: 1_024,
            }),
            ..Default::default()
        });
        let items = vec![pdf, item("older text", ItemKind::Text, "phone", 100)];
        assert_eq!(choose(true, "laptop", None, &items, &[]), None);
    }

    #[test]
    fn picks_the_newest_image_from_another_device() {
        let items = vec![
            item("photo", ItemKind::File, "phone", 200),
            item("older text", ItemKind::Text, "phone", 100),
        ];
        assert_eq!(
            choose(true, "laptop", None, &items, &[]),
            Some(CopyChoice::Image {
                id: "photo".into(),
                mime: "image/png".into(),
            })
        );
    }

    #[test]
    fn skips_an_image_whose_bytes_are_not_here_yet() {
        let items = vec![
            item("photo", ItemKind::File, "phone", 200),
            item("older text", ItemKind::Text, "phone", 100),
        ];
        assert_eq!(
            choose(true, "laptop", None, &items, &["photo".to_owned()]),
            None
        );
    }

    #[test]
    fn skips_an_image_over_the_size_cap() {
        let mut huge = item("huge", ItemKind::File, "phone", 200);
        if let Some(content) = huge.content.as_mut()
            && let Some(blob) = content.blob.as_mut()
        {
            blob.size = scrip_core::clipboard::MAX_IMAGE_BYTES + 1;
        }
        assert_eq!(choose(true, "laptop", None, &[huge], &[]), None);
    }

    #[test]
    fn skips_an_image_whose_details_have_not_arrived() {
        let mut pending = item("photo", ItemKind::File, "phone", 200);
        pending.content = None;
        assert_eq!(choose(true, "laptop", None, &[pending], &[]), None);
    }

    #[test]
    fn does_not_copy_the_same_clip_twice() {
        let items = vec![item("a", ItemKind::Text, "phone", 1)];
        assert_eq!(choose(true, "laptop", Some("a"), &items, &[]), None);
        let photo = vec![item("photo", ItemKind::File, "phone", 1)];
        assert_eq!(choose(true, "laptop", Some("photo"), &photo, &[]), None);
    }

    #[test]
    fn skips_content_that_has_not_arrived_or_is_blank() {
        let mut items = vec![item("a", ItemKind::Text, "phone", 1)];
        items[0].content = None;
        assert_eq!(choose(true, "laptop", None, &items, &[]), None);

        let mut items = vec![item("a", ItemKind::Text, "phone", 1)];
        items[0].content = Some(ItemContent {
            inline_text: Some(" \n ".into()),
            ..Default::default()
        });
        assert_eq!(choose(true, "laptop", None, &items, &[]), None);
    }

    #[test]
    fn a_link_is_copied_without_tracking_parameters() {
        let items = vec![item("a", ItemKind::Link, "phone", 1)];
        assert_eq!(
            choose(true, "laptop", None, &items, &[]),
            Some(CopyChoice::Text {
                id: "a".into(),
                text: "https://example.com/a".into(),
            })
        );
    }

    #[test]
    fn a_tie_on_time_is_broken_by_id_so_the_choice_is_stable() {
        let items = vec![
            item("b", ItemKind::Text, "phone", 50),
            item("a", ItemKind::Text, "phone", 50),
        ];
        assert_eq!(
            choose(true, "laptop", None, &items, &[]).map(|c| c.id().to_owned()),
            Some("b".into())
        );
    }
}
