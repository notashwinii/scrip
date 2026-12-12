//! Property-based adversarial tests for the data layer: arbitrary or mutated peer input must
//! never panic, never corrupt local state, and must leave the engine usable.

use proptest::prelude::*;
use scrip_core::doc::ScripDoc;
use scrip_core::model::{ItemContent, ItemKind, validate_content};
use scrip_core::{Engine, NewItem, clean_tracking_url};

const NOW: i64 = 1_800_000_000_000;

fn valid_updates() -> Vec<u8> {
    let doc = ScripDoc::new();
    let _ = doc.set_scratchpad("hello");
    let _ = doc.add_item(
        &uuid::Uuid::now_v7().to_string(),
        ItemKind::Text,
        &"ab".repeat(32),
        "peer",
        NOW,
    );
    doc.updates_since(&[]).unwrap_or_default()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_bytes_never_panic_the_engine(bytes in proptest::collection::vec(any::<u8>(), 0..2048)) {
        let mut engine = Engine::in_memory("fuzz").map_err(|e| TestCaseError::fail(e.to_string()))?;
        let _ = engine.apply_remote(&bytes, NOW);
        let _ = engine.updates_since(&bytes);
        // The engine is still fully usable afterwards.
        let added = engine.add(NewItem::Text { text: "ok".into() }, NOW);
        prop_assert!(added.is_ok());
        prop_assert_eq!(engine.feed(NOW, None, 10, 0).map(|f| f.len()).ok(), Some(1));
    }

    #[test]
    fn mutated_valid_updates_never_panic(
        flips in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
        truncate in any::<prop::sample::Index>(),
    ) {
        let mut bytes = valid_updates();
        prop_assume!(!bytes.is_empty());
        for (i, v) in flips {
            let at = i.index(bytes.len());
            bytes[at] ^= v;
        }
        bytes.truncate(truncate.index(bytes.len()) + 1);
        let mut engine = Engine::in_memory("fuzz").map_err(|e| TestCaseError::fail(e.to_string()))?;
        let _ = engine.apply_remote(&bytes, NOW);
        let added = engine.add(NewItem::Text { text: "still works".into() }, NOW);
        prop_assert!(added.is_ok());
    }

    #[test]
    fn content_validation_and_url_cleaning_never_panic(
        text in ".{0,200}",
        url in ".{0,300}",
        title in proptest::option::of(".{0,80}"),
    ) {
        let _ = clean_tracking_url(&url);
        for kind in [ItemKind::Text, ItemKind::Link, ItemKind::File] {
            let c = ItemContent { inline_text: Some(text.clone()), raw_url: Some(url.clone()), title: title.clone(), ..Default::default() };
            let _ = validate_content(kind, &c);
        }
    }

    #[test]
    fn local_links_are_only_ever_stored_as_http_s(url in ".{0,200}") {
        let mut engine = Engine::in_memory("fuzz").map_err(|e| TestCaseError::fail(e.to_string()))?;
        if let Ok(item) = engine.add(NewItem::Link { url, title: None }, NOW) {
            let content = item.content.ok_or_else(|| TestCaseError::fail("missing content"))?;
            for u in [content.raw_url, content.inline_text].into_iter().flatten() {
                prop_assert!(u.starts_with("http://") || u.starts_with("https://"), "stored {u}");
            }
        }
    }

    #[test]
    fn search_queries_never_panic_or_error(q in ".{0,400}") {
        let mut engine = Engine::in_memory("fuzz").map_err(|e| TestCaseError::fail(e.to_string()))?;
        let _ = engine.add(NewItem::Text { text: "needle 100% _x_".into() }, NOW);
        prop_assert!(engine.feed(NOW, Some(&q), 10, 0).is_ok());
    }
}
