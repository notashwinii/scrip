//! Multi-device engine tests with real on-disk state in temp directories.

use scrip_core::{APP_BUNDLE_ID, Engine, ItemStatus, NewItem, Result, clean_tracking_url};

const NOW: i64 = 1_800_000_000_000;

#[test]
fn bundle_id_and_url_cleaning_end_to_end() {
    assert_eq!(APP_BUNDLE_ID, "com.ashwini.scrip");
    let oauth_magic = "https://app.example.com/callback?code=xyz&state=999&utm_medium=login";
    let out = clean_tracking_url(oauth_magic);
    assert!(out.is_some_and(|o| o.cleaned == oauth_magic && o.stripped_params.is_empty()));
}

/// Bidirectional exchange of missing updates, as the sync ALPN will do over QUIC.
fn sync(a: &mut Engine, b: &mut Engine) -> Result<()> {
    let to_b = a.updates_since(&b.version_vector())?;
    let to_a = b.updates_since(&a.version_vector())?;
    b.apply_remote(&to_b)?;
    a.apply_remote(&to_a)?;
    Ok(())
}

#[test]
fn two_devices_edit_offline_converge_and_survive_restart() -> Result<()> {
    let laptop_dir = tempfile::tempdir()?;
    let phone_dir = tempfile::tempdir()?;
    let mut laptop = Engine::open(laptop_dir.path(), "laptop")?;
    let mut phone = Engine::open(phone_dir.path(), "phone")?;

    laptop.set_scratchpad("todo:\n- milk")?;
    let link = laptop.add(
        NewItem::Link {
            url: "https://news.example/a?utm_source=x&id=7".into(),
            title: None,
        },
        NOW,
    )?;
    sync(&mut laptop, &mut phone)?;
    assert_eq!(phone.scratchpad(), "todo:\n- milk");

    // Both go offline and edit concurrently.
    laptop.set_scratchpad("todo:\n- milk\n- eggs")?;
    laptop.set_pinned(&link.id, true)?;
    phone.set_scratchpad("TODO:\n- milk")?;
    let note = phone.add(
        NewItem::Text {
            text: "door code 4411".into(),
        },
        NOW + 1_000,
    )?;
    phone.burn(&note.id)?;
    let photo = phone.add(
        NewItem::Text {
            text: "snippet".into(),
        },
        NOW + 2_000,
    )?;

    sync(&mut laptop, &mut phone)?;
    assert_eq!(laptop.scratchpad(), phone.scratchpad());
    assert_eq!(laptop.scratchpad(), "TODO:\n- milk\n- eggs");

    let feed_ids = |e: &Engine| -> Result<Vec<String>> {
        Ok(e.feed(NOW + 3_000, None, 50, 0)?
            .into_iter()
            .map(|i| i.id)
            .collect())
    };
    // Pinned link first, then the newest active item; the burned note is gone everywhere.
    assert_eq!(feed_ids(&laptop)?, [link.id.clone(), photo.id.clone()]);
    assert_eq!(feed_ids(&phone)?, feed_ids(&laptop)?);
    assert_eq!(laptop.item(&note.id)?.status, ItemStatus::Burned);
    assert_eq!(laptop.item(&note.id)?.inline_text, None);

    // Restart both devices from disk: state and view are intact, and syncing is a no-op.
    drop(laptop);
    drop(phone);
    let mut laptop = Engine::open(laptop_dir.path(), "laptop")?;
    let mut phone = Engine::open(phone_dir.path(), "phone")?;
    assert_eq!(feed_ids(&laptop)?, [link.id.clone(), photo.id]);
    assert_eq!(
        laptop.item(&link.id)?.inline_text.as_deref(),
        Some("https://news.example/a?id=7")
    );
    assert!(!laptop.apply_remote(&phone.updates_since(&laptop.version_vector())?)?);

    // Edits after restart still merge (fresh peer ids never collide with old history).
    phone.set_scratchpad("TODO:\n- milk\n- eggs\n- bread")?;
    sync(&mut laptop, &mut phone)?;
    assert_eq!(laptop.scratchpad(), "TODO:\n- milk\n- eggs\n- bread");
    Ok(())
}

#[test]
fn ttl_expiry_hides_unpinned_items_and_search_filters() -> Result<()> {
    let mut e = Engine::in_memory("dev")?;
    let keep = e.add(
        NewItem::Text {
            text: "keep this".into(),
        },
        NOW,
    )?;
    e.add(
        NewItem::Text {
            text: "ephemeral".into(),
        },
        NOW,
    )?;
    e.set_pinned(&keep.id, true)?;
    let week = 7 * 24 * 60 * 60 * 1000;
    assert_eq!(e.feed(NOW + week - 1, None, 10, 0)?.len(), 2);
    let after = e.feed(NOW + week, None, 10, 0)?;
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, keep.id);
    assert_eq!(e.feed(NOW, Some("EPHEM"), 10, 0)?.len(), 1);
    Ok(())
}
