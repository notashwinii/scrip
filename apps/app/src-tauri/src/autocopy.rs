//! Picking the clip to copy when the app opens on a phone.
//!
//! The decision is pure: a flag, this device's name, the last id copied this way, and the feed.
//! It never touches the clipboard or the service, so every "copy this" and every "skip this"
//! case is tested directly. [`crate::mobile`] asks the service for the feed and does the copy.

use scrip_core::{Item, ItemKind};

/// The clip chosen for the clipboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyChoice {
    pub id: String,
    pub text: String,
}

/// The newest clip, when it is a text or link from another device and was not copied this way
/// before. A file (or a clip authored here) as the newest clip skips the whole open, rather than
/// falling back to an older text: the person expects the newest thing they received.
///
/// `items` may be in any order; the newest by `created_at_ms` wins (ties by id, so the choice is
/// stable). Links are copied with their tracking parameters removed, as the copy button does.
pub fn choose(
    enabled: bool,
    this_device: &str,
    last_copied: Option<&str>,
    items: &[Item],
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
    let text = match newest.kind {
        ItemKind::Text => content.inline_text.as_deref(),
        ItemKind::Link => content.raw_url.as_deref(),
        ItemKind::File => None,
    }?;
    if text.trim().is_empty() {
        return None;
    }
    let text = if newest.kind == ItemKind::Link {
        scrip_core::clean_tracking_url(text).map_or_else(|| text.to_owned(), |clean| clean.cleaned)
    } else {
        text.to_owned()
    };
    Some(CopyChoice {
        id: newest.id.clone(),
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrip_core::{ItemContent, ItemStatus};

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
                title: Some("photo.jpg".into()),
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
            choose(true, "laptop", None, &items),
            Some(CopyChoice {
                id: "newer".into(),
                text: "newer body".into(),
            })
        );
    }

    #[test]
    fn skips_while_the_setting_is_off() {
        let items = vec![item("a", ItemKind::Text, "phone", 1)];
        assert_eq!(choose(false, "laptop", None, &items), None);
    }

    #[test]
    fn skips_the_newest_clip_when_this_device_authored_it() {
        let items = vec![
            item("mine", ItemKind::Text, "laptop", 200),
            item("theirs", ItemKind::Text, "phone", 100),
        ];
        assert_eq!(choose(true, "laptop", None, &items), None);
    }

    #[test]
    fn skips_a_file_as_the_newest_clip_instead_of_reaching_back() {
        let items = vec![
            item("photo", ItemKind::File, "phone", 200),
            item("older text", ItemKind::Text, "phone", 100),
        ];
        assert_eq!(choose(true, "laptop", None, &items), None);
    }

    #[test]
    fn does_not_copy_the_same_clip_twice() {
        let items = vec![item("a", ItemKind::Text, "phone", 1)];
        assert_eq!(choose(true, "laptop", Some("a"), &items), None);
    }

    #[test]
    fn skips_content_that_has_not_arrived_or_is_blank() {
        let mut items = vec![item("a", ItemKind::Text, "phone", 1)];
        items[0].content = None;
        assert_eq!(choose(true, "laptop", None, &items), None);

        let mut items = vec![item("a", ItemKind::Text, "phone", 1)];
        items[0].content = Some(ItemContent {
            inline_text: Some(" \n ".into()),
            ..Default::default()
        });
        assert_eq!(choose(true, "laptop", None, &items), None);
    }

    #[test]
    fn a_link_is_copied_without_tracking_parameters() {
        let items = vec![item("a", ItemKind::Link, "phone", 1)];
        assert_eq!(
            choose(true, "laptop", None, &items),
            Some(CopyChoice {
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
            choose(true, "laptop", None, &items).map(|c| c.id),
            Some("b".into())
        );
    }
}
