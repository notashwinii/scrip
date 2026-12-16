//! Multi-device engine tests with real on-disk state in temp directories.

use std::path::Path;

use scrip_core::doc::{MAX_SCRATCHPAD, ScripDoc};
use scrip_core::engine::{DB_FILE, GC_GRACE_MS, SNAPSHOT_COMPACT_EVERY};
use scrip_core::model::ContentRecord;
use scrip_core::{
    APP_BUNDLE_ID, Engine, Item, ItemContent, ItemStatus, NewItem, Result, clean_tracking_url,
};

const NOW: i64 = 1_800_000_000_000;

/// `export_content` without a byte budget, for tests.
trait ExportAll {
    fn export_all(&self, ids: &[String], now: i64) -> Result<Vec<(String, ContentRecord)>>;
}

impl ExportAll for Engine {
    fn export_all(&self, ids: &[String], now: i64) -> Result<Vec<(String, ContentRecord)>> {
        self.export_content(ids, now, usize::MAX)
    }
}
const WEEK: i64 = 7 * 24 * 60 * 60 * 1000;

#[test]
fn bundle_id_and_url_cleaning_end_to_end() {
    assert_eq!(APP_BUNDLE_ID, "com.ashwini.scrip");
    let oauth_magic = "https://app.example.com/callback?code=xyz&state=999&utm_medium=login";
    let out = clean_tracking_url(oauth_magic);
    assert!(out.is_some_and(|o| o.cleaned == oauth_magic && o.stripped_params.is_empty()));
}

/// Both halves of a sync, as the network layer will run them over the sync ALPN.
fn sync(a: &mut Engine, b: &mut Engine, now: i64) -> Result<()> {
    let to_b = a.updates_since(&b.version_vector())?;
    let to_a = b.updates_since(&a.version_vector())?;
    b.apply_remote(&to_b, now)?;
    a.apply_remote(&to_a, now)?;
    let want_b = b.missing_content(now)?;
    b.import_content(a.export_all(&want_b, now)?, now)?;
    let want_a = a.missing_content(now)?;
    a.import_content(b.export_all(&want_a, now)?, now)?;
    Ok(())
}

fn text_of(item: &Item) -> Option<&str> {
    item.content.as_ref().and_then(|c| c.inline_text.as_deref())
}

fn feed_ids(e: &Engine, now: i64) -> Result<Vec<String>> {
    Ok(e.feed(now, None, 50, 0)?
        .into_iter()
        .map(|i| i.id)
        .collect())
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
    sync(&mut laptop, &mut phone, NOW)?;
    assert_eq!(phone.scratchpad(), "todo:\n- milk");
    assert_eq!(
        text_of(&phone.item(&link.id)?),
        Some("https://news.example/a?id=7")
    );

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
    let snippet = phone.add(
        NewItem::Text {
            text: "snippet".into(),
        },
        NOW + 2_000,
    )?;

    sync(&mut laptop, &mut phone, NOW + 2_500)?;
    assert_eq!(laptop.scratchpad(), phone.scratchpad());
    assert_eq!(laptop.scratchpad(), "TODO:\n- milk\n- eggs");
    assert_eq!(
        feed_ids(&laptop, NOW + 3_000)?,
        [link.id.clone(), snippet.id.clone()]
    );
    assert_eq!(
        feed_ids(&phone, NOW + 3_000)?,
        feed_ids(&laptop, NOW + 3_000)?
    );
    assert_eq!(text_of(&laptop.item(&snippet.id)?), Some("snippet"));
    assert_eq!(laptop.item(&note.id)?.status, ItemStatus::Burned);
    assert_eq!(laptop.item(&note.id)?.content, None);

    // Restart both from disk: state and view intact, and re-syncing is a no-op.
    drop(laptop);
    drop(phone);
    let mut laptop = Engine::open(laptop_dir.path(), "laptop")?;
    let mut phone = Engine::open(phone_dir.path(), "phone")?;
    assert_eq!(
        feed_ids(&laptop, NOW + 3_000)?,
        [link.id.clone(), snippet.id]
    );
    assert!(!laptop.apply_remote(&phone.updates_since(&laptop.version_vector())?, NOW + 4_000)?);
    assert!(laptop.missing_content(NOW + 4_000)?.is_empty());

    // Edits after restart still merge (fresh peer ids never collide with old history).
    phone.set_scratchpad("TODO:\n- milk\n- eggs\n- bread")?;
    sync(&mut laptop, &mut phone, NOW + 5_000)?;
    assert_eq!(laptop.scratchpad(), "TODO:\n- milk\n- eggs\n- bread");
    Ok(())
}

fn dir_contains(dir: &Path, needle: &[u8]) -> Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let bytes = std::fs::read(entry?.path())?;
        if bytes.windows(needle.len()).any(|w| w == needle) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Burn is a purge: the secret never enters sync history, is destroyed on every device that
/// held it (even while the engine is still open), and a device paired later cannot obtain it.
#[test]
fn burned_content_is_purged_from_history_disk_and_new_peers() -> Result<()> {
    const SECRET: &[u8] = b"SECRETPASSWORD123";
    let a_dir = tempfile::tempdir()?;
    let b_dir = tempfile::tempdir()?;
    let mut a = Engine::open(a_dir.path(), "a")?;
    let mut b = Engine::open(b_dir.path(), "b")?;

    let item = a.add(
        NewItem::Text {
            text: String::from_utf8_lossy(SECRET).into_owned(),
        },
        NOW,
    )?;
    sync(&mut a, &mut b, NOW)?;
    assert_eq!(text_of(&b.item(&item.id)?).map(str::as_bytes), Some(SECRET));
    assert!(
        !a.updates_since(&[])?
            .windows(SECRET.len())
            .any(|w| w == SECRET)
    );

    a.burn(&item.id)?;
    sync(&mut a, &mut b, NOW + 1)?;
    assert_eq!(b.item(&item.id)?.content, None);
    assert!(
        !dir_contains(a_dir.path(), SECRET)?,
        "secret left in a's files while open"
    );
    assert!(
        !dir_contains(b_dir.path(), SECRET)?,
        "secret left in b's files while open"
    );

    let mut late = Engine::in_memory("late")?;
    sync(&mut a, &mut late, NOW + 2)?;
    assert_eq!(late.item(&item.id)?.status, ItemStatus::Burned);
    assert!(
        late.export_all(std::slice::from_ref(&item.id), NOW + 2)?
            .is_empty()
    );

    drop(a);
    drop(b);
    assert!(
        !dir_contains(a_dir.path(), SECRET)?,
        "secret left in a's files"
    );
    assert!(
        !dir_contains(b_dir.path(), SECRET)?,
        "secret left in b's files"
    );
    Ok(())
}

#[test]
fn forged_or_unsolicited_content_is_rejected() -> Result<()> {
    let mut a = Engine::in_memory("a")?;
    let mut b = Engine::in_memory("b")?;
    let link = a.add(
        NewItem::Link {
            url: "https://ok.example".into(),
            title: None,
        },
        NOW,
    )?;
    b.apply_remote(&a.updates_since(&b.version_vector())?, NOW)?;
    let wanted = b.missing_content(NOW)?;
    assert_eq!(wanted, std::slice::from_ref(&link.id));

    // Well-formed but substituted content does not open the item's commitment.
    let forged = ContentRecord::seal(ItemContent {
        raw_url: Some("https://evil.example".into()),
        inline_text: Some("https://evil.example".into()),
        ..Default::default()
    })?;
    let unsolicited = (
        "not-an-item".to_owned(),
        ContentRecord::seal(ItemContent::default())?,
    );
    assert_eq!(
        b.import_content(vec![(link.id.clone(), forged), unsolicited], NOW)?,
        0
    );
    assert_eq!(b.item(&link.id)?.content, None);

    assert_eq!(b.import_content(a.export_all(&wanted, NOW)?, NOW)?, 1);
    assert_eq!(text_of(&b.item(&link.id)?), Some("https://ok.example/"));
    Ok(())
}

/// A hostile peer keeps a copy of a secret, then tries to revive it after the burn, either
/// under the burned id or under a new item whose metadata it controls.
#[test]
fn aliased_item_cannot_revive_burned_content() -> Result<()> {
    let mut victim = Engine::in_memory("victim")?;
    let mut rogue = Engine::in_memory("rogue")?;
    let secret = victim.add(
        NewItem::Text {
            text: "SECRET-4411".into(),
        },
        NOW,
    )?;
    sync(&mut victim, &mut rogue, NOW)?;
    let stolen = rogue.export_all(std::slice::from_ref(&secret.id), NOW)?;
    assert_eq!(stolen.len(), 1);

    victim.burn(&secret.id)?;
    let alias = rogue.add(
        NewItem::Text {
            text: "decoy".into(),
        },
        NOW + 1,
    )?;
    sync(&mut victim, &mut rogue, NOW + 2)?;
    let mut replay = stolen.clone();
    replay.push((alias.id.clone(), stolen[0].1.clone()));
    assert_eq!(victim.import_content(replay, NOW + 3)?, 0);
    assert_eq!(victim.item(&secret.id)?.content, None);
    assert_eq!(text_of(&victim.item(&alias.id)?), Some("decoy"));
    assert!(
        victim
            .export_all(std::slice::from_ref(&secret.id), NOW + 3)?
            .is_empty()
    );
    Ok(())
}

/// A peer that deletes the CRDT burn marker and rewrites status cannot un-burn an item on a
/// device that has already seen the burn.
#[test]
fn local_burn_record_survives_crdt_tampering() -> Result<()> {
    let mut honest = Engine::in_memory("honest")?;
    let item = honest.add(
        NewItem::Text {
            text: "gone".into(),
        },
        NOW,
    )?;
    let rogue = ScripDoc::new();
    rogue.apply_updates(&honest.updates_since(&[])?)?;
    honest.burn(&item.id)?;
    rogue.apply_updates(&honest.updates_since(&rogue.version_vector())?)?;
    rogue.unburn_for_test(&item.id)?;
    assert_eq!(rogue.item(&item.id)?.status, ItemStatus::Active);

    honest.apply_remote(&rogue.updates_since(&honest.version_vector())?, NOW + 1)?;
    assert_eq!(honest.item(&item.id)?.status, ItemStatus::Burned);
    assert!(honest.missing_content(NOW + 1)?.is_empty());
    assert!(feed_ids(&honest, NOW + 1)?.is_empty());
    Ok(())
}

#[test]
fn oversized_merged_scratchpad_is_trimmed_without_wedging_sync() -> Result<()> {
    let mut honest = Engine::in_memory("honest")?;
    honest.set_scratchpad("keep")?;
    // Two peers each stay under the cap locally, but their concurrent edits merge past it.
    let half = "x".repeat(MAX_SCRATCHPAD / 2 + 1);
    let r1 = ScripDoc::new();
    let r2 = ScripDoc::new();
    for r in [&r1, &r2] {
        r.apply_updates(&honest.updates_since(&[])?)?;
    }
    r1.set_scratchpad(&format!("keep{half}"))?;
    r2.set_scratchpad(&format!("{half}keep"))?;
    r1.apply_updates(&r2.updates_since(&r1.version_vector())?)?;
    assert!(r1.scratchpad().len() > MAX_SCRATCHPAD);

    // Accepted (sync keeps working) but trimmed back under the cap with a local edit...
    assert!(honest.apply_remote(&r1.updates_since(&honest.version_vector())?, NOW)?);
    assert!(honest.scratchpad().len() <= MAX_SCRATCHPAD);
    // ...which converges the peer too.
    r1.apply_updates(&honest.updates_since(&r1.version_vector())?)?;
    assert_eq!(r1.scratchpad(), honest.scratchpad());
    let item = honest.add(
        NewItem::Text {
            text: "later".into(),
        },
        NOW + 1,
    )?;
    r1.apply_updates(&honest.updates_since(&r1.version_vector())?)?;
    assert!(r1.item(&item.id).is_ok());
    Ok(())
}

/// A peer burns an item and corrupts its other fields in the same update, hoping the burn is
/// skipped as "malformed" and the content survives.
#[test]
fn burn_hidden_behind_a_malformed_item_still_purges() -> Result<()> {
    let mut honest = Engine::in_memory("honest")?;
    let item = honest.add(
        NewItem::Text {
            text: "purge me".into(),
        },
        NOW,
    )?;
    let rogue = ScripDoc::new();
    rogue.apply_updates(&honest.updates_since(&[])?)?;
    rogue.burn_and_corrupt_for_test(&item.id)?;
    honest.apply_remote(&rogue.updates_since(&honest.version_vector())?, NOW + 1)?;
    assert!(
        honest
            .export_all(std::slice::from_ref(&item.id), NOW + 1)?
            .is_empty()
    );
    assert!(honest.missing_content(NOW + 1)?.is_empty());
    assert!(feed_ids(&honest, NOW + 1)?.is_empty());
    Ok(())
}

#[test]
fn garbage_collection_destroys_expired_content_after_grace() -> Result<()> {
    let mut e = Engine::in_memory("dev")?;
    let pinned = e.add(
        NewItem::Text {
            text: "keep".into(),
        },
        NOW,
    )?;
    let old = e.add(NewItem::Text { text: "old".into() }, NOW)?;
    e.set_pinned(&pinned.id, true)?;
    // Within the grace period nothing is destroyed, so a late pin still works.
    assert_eq!(e.collect_garbage(NOW + WEEK + 1)?, 0);
    let after_grace = NOW + WEEK + GC_GRACE_MS + 1;
    assert_eq!(e.collect_garbage(after_grace)?, 1);
    assert_eq!(e.item(&old.id)?.content, None);
    assert_eq!(text_of(&e.item(&pinned.id)?), Some("keep"));
    // Expired content is not re-requested from peers either.
    assert!(e.missing_content(after_grace)?.is_empty());
    Ok(())
}

#[test]
fn local_input_is_validated() -> Result<()> {
    let mut e = Engine::in_memory("dev")?;
    for bad in ["javascript:alert(1)", "file:///etc/passwd", "not a url"] {
        assert!(
            e.add(
                NewItem::Link {
                    url: bad.into(),
                    title: None
                },
                NOW
            )
            .is_err(),
            "{bad}"
        );
    }
    assert!(
        e.add(
            NewItem::Text {
                text: "x".repeat(32 * 1024 + 1)
            },
            NOW
        )
        .is_err()
    );
    assert!(e.feed(NOW, None, 10, 0)?.is_empty());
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
    assert_eq!(e.feed(NOW + WEEK - 1, None, 10, 0)?.len(), 2);
    assert_eq!(feed_ids(&e, NOW + WEEK)?, [keep.id]);
    assert_eq!(e.feed(NOW, Some("EPHEM"), 10, 0)?.len(), 1);
    Ok(())
}

#[test]
fn data_directory_is_private_and_single_owner() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path().join("scrip");
    let _owner = Engine::open(&dir, "a")?;
    assert!(
        Engine::open(&dir, "b").is_err(),
        "second engine must not open the same directory"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&dir)?.permissions().mode() & 0o077, 0);
        let db = std::fs::metadata(dir.join(DB_FILE))?;
        assert_eq!(db.permissions().mode() & 0o777, 0o600);
    }
    Ok(())
}

/// An honest burn and a rogue un-burn arrive in the same import batch.
#[test]
fn burn_undone_within_one_batch_still_purges() -> Result<()> {
    let mut author = Engine::in_memory("author")?;
    let mut bystander = Engine::in_memory("bystander")?;
    let item = author.add(
        NewItem::Text {
            text: "BATCHSECRET".into(),
        },
        NOW,
    )?;
    sync(&mut author, &mut bystander, NOW)?;
    let rogue = ScripDoc::new();
    rogue.apply_updates(&author.updates_since(&[])?)?;
    author.burn(&item.id)?;
    rogue.apply_updates(&author.updates_since(&rogue.version_vector())?)?;
    rogue.unburn_for_test(&item.id)?;

    // The bystander only ever hears from the rogue: burn and un-burn in one batch.
    bystander.apply_remote(&rogue.updates_since(&bystander.version_vector())?, NOW + 1)?;
    assert_eq!(bystander.item(&item.id)?.status, ItemStatus::Burned);
    assert_eq!(bystander.item(&item.id)?.content, None);
    Ok(())
}

/// A far-future creation time must not make content immortal on this device.
#[test]
fn future_dated_items_are_still_garbage_collected() -> Result<()> {
    let mut rogue = Engine::in_memory("rogue")?;
    let mut honest = Engine::in_memory("honest")?;
    let liar = rogue.add(
        NewItem::Text {
            text: "forever?".into(),
        },
        i64::MAX / 4,
    )?;
    sync(&mut rogue, &mut honest, NOW)?;
    assert!(honest.item(&liar.id)?.content.is_some());
    let past_everything = NOW + scrip_core::model::MAX_CLOCK_SKEW_MS + WEEK + GC_GRACE_MS + 1;
    assert_eq!(honest.collect_garbage(past_everything)?, 1);
    assert_eq!(honest.item(&liar.id)?.content, None);
    Ok(())
}

/// Expired content is not fetched during the grace period, and purged content stays purged
/// even if the clock steps backwards.
#[test]
fn expired_and_purged_content_is_never_refetched() -> Result<()> {
    let mut a = Engine::in_memory("a")?;
    let mut b = Engine::in_memory("b")?;
    let item = a.add(
        NewItem::Text {
            text: "short-lived".into(),
        },
        NOW,
    )?;
    b.apply_remote(&a.updates_since(&b.version_vector())?, NOW)?;
    // One hour after expiry: the peer still retains it, but b does not ask for it.
    let after_expiry = NOW + WEEK + 3_600_000;
    assert!(b.missing_content(after_expiry)?.is_empty());
    assert_eq!(
        b.import_content(
            a.export_all(std::slice::from_ref(&item.id), after_expiry)?,
            after_expiry
        )?,
        0
    );

    // a garbage-collects it; a clock step back must not bring it back.
    assert_eq!(a.collect_garbage(NOW + WEEK + GC_GRACE_MS + 1)?, 1);
    assert!(a.missing_content(NOW)?.is_empty());
    Ok(())
}

#[test]
fn import_never_overwrites_stored_content_and_export_dedupes() -> Result<()> {
    let mut a = Engine::in_memory("a")?;
    let mut b = Engine::in_memory("b")?;
    let item = a.add(
        NewItem::Text {
            text: "original".into(),
        },
        NOW,
    )?;
    sync(&mut a, &mut b, NOW)?;
    let records = a.export_all(&[item.id.clone(), item.id.clone(), item.id.clone()], NOW)?;
    assert_eq!(records.len(), 1);
    assert_eq!(b.import_content(records, NOW)?, 0, "already stored");
    let feed = b.feed(NOW, None, 10, 0)?;
    assert_eq!(text_of(&feed[0]), Some("original"));
    assert_eq!(text_of(&b.item(&item.id)?), Some("original"));
    Ok(())
}

#[test]
fn unfulfilled_content_requests_move_to_the_back() -> Result<()> {
    let mut a = Engine::in_memory("a")?;
    let mut b = Engine::in_memory("b")?;
    let old = a.add(NewItem::Text { text: "old".into() }, NOW)?;
    let new = a.add(NewItem::Text { text: "new".into() }, NOW + 1_000)?;
    b.apply_remote(&a.updates_since(&b.version_vector())?, NOW + 2_000)?;
    assert_eq!(
        b.missing_content(NOW + 2_000)?,
        [new.id.clone(), old.id.clone()]
    );
    b.note_unfulfilled(std::slice::from_ref(&new.id));
    assert_eq!(b.missing_content(NOW + 2_000)?, [old.id, new.id]);
    Ok(())
}

#[test]
fn export_respects_the_byte_budget() -> Result<()> {
    let mut a = Engine::in_memory("a")?;
    let x = a.add(
        NewItem::Text {
            text: "x".repeat(1_000),
        },
        NOW,
    )?;
    let y = a.add(
        NewItem::Text {
            text: "y".repeat(1_000),
        },
        NOW,
    )?;
    let ids = [x.id, y.id];
    assert_eq!(a.export_content(&ids, NOW, usize::MAX)?.len(), 2);
    assert_eq!(a.export_content(&ids, NOW, 1_500)?.len(), 1);
    assert!(a.export_content(&ids, NOW, 10)?.is_empty());
    Ok(())
}

#[test]
fn purged_items_leave_the_feed_and_cannot_be_pinned() -> Result<()> {
    let mut e = Engine::in_memory("dev")?;
    let item = e.add(
        NewItem::Text {
            text: "gone soon".into(),
        },
        NOW,
    )?;
    let after_grace = NOW + WEEK + GC_GRACE_MS + 1;
    assert_eq!(e.collect_garbage(after_grace)?, 1);
    assert!(e.set_pinned(&item.id, true).is_err());
    assert!(
        e.feed(NOW, None, 10, 0)?.is_empty(),
        "no contentless ghost card, even if the clock steps back"
    );
    Ok(())
}

#[test]
fn paired_flag_is_local_and_survives_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    {
        let mut e = Engine::open(dir.path(), "a")?;
        assert!(!e.is_paired());
        e.admit(&hex::encode([7u8; 32]), "joiner", NOW)?;
        assert!(e.is_paired());
    }
    assert!(Engine::open(dir.path(), "a")?.is_paired());
    Ok(())
}

/// A member rewrites the content commitment of someone else's item and serves its own record.
/// This device pinned the commitment when it first saw the item, so the swap is refused and the
/// genuine content is still accepted.
#[test]
fn rewritten_commitment_cannot_substitute_content() -> Result<()> {
    let mut author = Engine::in_memory("author")?;
    let mut victim = Engine::in_memory("victim")?;
    let link = author.add(
        NewItem::Link {
            url: "https://bank.example/login".into(),
            title: None,
        },
        NOW,
    )?;
    victim.apply_remote(&author.updates_since(&victim.version_vector())?, NOW)?;

    let rogue = ScripDoc::new();
    rogue.apply_updates(&author.updates_since(&[])?)?;
    let evil = ContentRecord::seal(ItemContent {
        raw_url: Some("https://bank-example.evil/login".into()),
        inline_text: Some("https://bank-example.evil/login".into()),
        ..Default::default()
    })?;
    let evil_commit = evil
        .commitment(&link.id)
        .ok_or(scrip_core::CoreError::Invalid("salt".into()))?;
    rogue.rewrite_commit_for_test(&link.id, &evil_commit)?;
    victim.apply_remote(&rogue.updates_since(&victim.version_vector())?, NOW + 1)?;

    assert_eq!(
        victim.import_content(vec![(link.id.clone(), evil)], NOW + 1)?,
        0
    );
    assert_eq!(
        victim.import_content(
            author.export_all(std::slice::from_ref(&link.id), NOW + 1)?,
            NOW + 1
        )?,
        1
    );
    assert_eq!(
        text_of(&victim.item(&link.id)?),
        Some("https://bank.example/login")
    );
    Ok(())
}

/// A hostile member deletes an item's metadata so the burn cannot be expressed in the CRDT;
/// burns by value still purge any device holding that item's content.
#[test]
fn burn_by_value_reaches_content_whose_metadata_was_deleted() -> Result<()> {
    let mut author = Engine::in_memory("author")?;
    let mut holder = Engine::in_memory("holder")?;
    let item = author.add(
        NewItem::Text {
            text: "erase me".into(),
        },
        NOW,
    )?;
    sync(&mut author, &mut holder, NOW)?;
    let rogue = ScripDoc::new();
    rogue.apply_updates(&holder.updates_since(&[])?)?;
    rogue.delete_item_for_test(&item.id)?;
    holder.apply_remote(&rogue.updates_since(&holder.version_vector())?, NOW + 1)?;

    // Losing the metadata already purges the orphaned content on import; burns by value then
    // find nothing left to destroy, and the burn is still recorded for propagation.
    author.burn(&item.id)?;
    holder.apply_peer_burns(&author.burned_ids(), NOW + 2)?;
    assert!(
        holder
            .export_all(std::slice::from_ref(&item.id), NOW + 2)?
            .is_empty()
    );
    assert!(holder.missing_content(NOW + 2)?.is_empty());
    Ok(())
}

#[test]
fn unsafe_data_directories_are_refused() -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let shared = root.path().join("shared");
        std::fs::create_dir(&shared)?;
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777))?;
        assert!(
            Engine::open(&shared, "a").is_err(),
            "a world-writable directory is refused"
        );

        let grouped = root.path().join("grouped");
        std::fs::create_dir(&grouped)?;
        std::fs::set_permissions(&grouped, std::fs::Permissions::from_mode(0o775))?;
        drop(Engine::open(&grouped, "a")?);
        assert_eq!(
            std::fs::metadata(&grouped)?.permissions().mode() & 0o777,
            0o700,
            "a group-writable directory of ours is closed, not refused"
        );

        let shared_home = root.path().join("home");
        std::fs::create_dir(&shared_home)?;
        std::fs::write(shared_home.join("notes.txt"), b"not ours")?;
        std::fs::set_permissions(&shared_home, std::fs::Permissions::from_mode(0o755))?;
        assert!(
            Engine::open(&shared_home, "a").is_err(),
            "a directory shared with other files is refused, not chmodded"
        );
        assert_eq!(
            std::fs::metadata(&shared_home)?.permissions().mode() & 0o777,
            0o755
        );

        let link = root.path().join("link");
        std::os::unix::fs::symlink(&grouped, &link)?;
        assert!(
            Engine::open(&link, "a").is_err(),
            "a symlinked data directory is refused"
        );

        let private = root.path().join("private");
        std::fs::create_dir(&private)?;
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700))?;
        std::os::unix::fs::symlink(root.path().join("elsewhere"), private.join(DB_FILE))?;
        assert!(
            Engine::open(&private, "a").is_err(),
            "a symlinked database is refused"
        );
    }
    Ok(())
}

#[test]
fn reset_returns_a_device_to_a_fresh_unpaired_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    {
        let mut e = Engine::open(dir.path(), "a")?;
        e.add(NewItem::Text { text: "old".into() }, NOW)?;
        e.admit(&hex::encode([7u8; 32]), "peer", NOW)?;
        assert!(e.has_local_data() && e.is_paired());
    }
    scrip_core::reset_data_dir(dir.path())?;
    let e = Engine::open(dir.path(), "a")?;
    assert!(!e.has_local_data());
    assert!(!e.is_paired());
    Ok(())
}

/// An editor that saves the whole scratchpad never undoes a change merged from another device
/// after it last read the text: a save based on an older version is refused and changes nothing.
#[test]
fn a_scratchpad_save_from_a_stale_base_is_refused() -> Result<()> {
    let laptop_dir = tempfile::tempdir()?;
    let phone_dir = tempfile::tempdir()?;
    let mut laptop = Engine::open(laptop_dir.path(), "laptop")?;
    let mut phone = Engine::open(phone_dir.path(), "phone")?;
    laptop.set_scratchpad("milk")?;
    sync(&mut laptop, &mut phone, NOW)?;

    // The laptop's editor read "milk"; meanwhile the phone's edit arrives.
    let base = laptop.scratchpad();
    phone.set_scratchpad("milk\neggs")?;
    sync(&mut laptop, &mut phone, NOW + 1_000)?;
    let refused = laptop.set_scratchpad_from(Some(&base), "oat milk");
    assert!(
        matches!(refused, Err(scrip_core::CoreError::Invalid(m)) if m == scrip_core::PAD_CHANGED)
    );
    assert_eq!(laptop.scratchpad(), "milk\neggs");

    // Saving from the current text goes through, and so does a save with no base (the CLI).
    laptop.set_scratchpad_from(Some("milk\neggs"), "oat milk\neggs")?;
    assert_eq!(laptop.scratchpad(), "oat milk\neggs");
    laptop.set_scratchpad_from(None, "replaced")?;
    assert_eq!(laptop.scratchpad(), "replaced");
    Ok(())
}

/// Writes between two snapshots are appended and replayed on open; when the log is compacted
/// the feed and content are still exactly what was written.
#[test]
fn appended_updates_survive_reopen_and_compaction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let writes = usize::try_from(SNAPSHOT_COMPACT_EVERY).unwrap_or(0) + 3;
    {
        let mut e = Engine::open(dir.path(), "a")?;
        for n in 0..writes {
            e.add(
                NewItem::Text {
                    text: format!("item {n}"),
                },
                NOW + i64::try_from(n).unwrap_or(0),
            )?;
        }
    }
    let e = Engine::open(dir.path(), "a")?;
    let feed = e.feed(NOW + 10_000, None, 1_000, 0)?;
    assert_eq!(feed.len(), writes);
    assert_eq!(
        feed[0]
            .content
            .as_ref()
            .and_then(|c| c.inline_text.as_deref()),
        Some(format!("item {}", writes - 1).as_str())
    );
    // A pin and a burn before the last reopen are reflected too.
    drop(e);
    let mut e = Engine::open(dir.path(), "a")?;
    let first = e.add(
        NewItem::Text {
            text: "pinned".into(),
        },
        NOW + 100_000,
    )?;
    e.set_pinned(&first.id, true)?;
    let doomed = e.add(
        NewItem::Text {
            text: "doomed".into(),
        },
        NOW + 100_001,
    )?;
    e.burn(&doomed.id)?;
    drop(e);
    let e = Engine::open(dir.path(), "a")?;
    let feed = e.feed(NOW + 200_000, None, 2_000, 0)?;
    assert_eq!(feed.first().map(|i| i.id.as_str()), Some(first.id.as_str()));
    assert!(feed.iter().all(|i| i.id != doomed.id));
    assert_eq!(e.item(&doomed.id)?.status, ItemStatus::Burned);
    Ok(())
}
