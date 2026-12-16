//! Release-mode performance benchmark for the hot paths touched by a normal add.
//!
//! Run with:
//!
//! ```sh
//! cargo test --release -p scrip-core --test perf_bench -- --ignored --nocapture
//! ```
//!
//! It uses a real on-disk engine in a temporary directory, so the numbers include SQLite
//! durability costs rather than an in-memory approximation. The sizes are deliberately small
//! enough to run on a laptop but large enough for per-write full-state rewrites to show.

use std::path::Path;
use std::time::{Duration, Instant};

use scrip_core::engine::now_ms as wall_now_ms;
use scrip_core::{Engine, NewItem, Result};

/// Feed size used for the status and reference lookups.
const LARGE: usize = 5_000;
/// Adds timed after the feed is pre-filled.
const SAMPLE_ADDS: usize = 20;
/// Upper bound on the feed window a status count / reference lookup may consider.
const RESOLVE_WINDOW: u32 = 10_000;

const BASE_MS: i64 = 1_800_000_000_000;

fn populate(engine: &mut Engine, count: usize) -> Result<()> {
    for i in 0..count {
        let text = format!("clip {i}: some representative text for a benchmark item");
        engine.add(
            NewItem::Text { text },
            BASE_MS.saturating_add(i64::try_from(i).unwrap_or(0)),
        )?;
    }
    Ok(())
}

/// Average wall time for one `add` of a text clip with `count` clips already in the feed.
fn time_add(engine: &mut Engine, count: usize) -> Result<Duration> {
    populate(engine, count)?;
    let start = Instant::now();
    for i in 0..SAMPLE_ADDS {
        let text = format!("timed clip {i}: some representative text for a benchmark item");
        engine.add(
            NewItem::Text { text },
            BASE_MS.saturating_add(i64::try_from(count + i).unwrap_or(0)),
        )?;
    }
    Ok(start.elapsed() / u32::try_from(SAMPLE_ADDS).unwrap_or(1))
}

/// The work a `Status` request does to report the visible item count.
fn status_item_count(engine: &Engine) -> Result<usize> {
    Ok(engine.feed(wall_now_ms(), None, RESOLVE_WINDOW, 0)?.len())
}

/// The work `resolve` does to match a short id suffix against visible items.
fn count_and_resolve(engine: &Engine) -> Result<(usize, usize)> {
    let ids: Vec<String> = engine
        .feed(wall_now_ms(), None, RESOLVE_WINDOW, 0)?
        .into_iter()
        .map(|item| item.id)
        .collect();
    let reference = ids
        .first()
        .map(|id| id[id.len().saturating_sub(6)..].to_owned())
        .unwrap_or_default();
    let matches = ids.iter().filter(|id| id.ends_with(&reference)).count();
    Ok((ids.len(), matches))
}

fn measure(label: &str, mut f: impl FnMut() -> Result<()>) -> Result<Duration> {
    // One warm-up, then a single measured run: these calls already aggregate many operations.
    f()?;
    let start = Instant::now();
    f()?;
    let elapsed = start.elapsed();
    println!("{label}\t{} us", elapsed.as_micros());
    Ok(elapsed)
}

fn bench_add(size: usize, dir: &Path) -> Result<()> {
    let mut engine = Engine::open(dir, "bench")?;
    let avg = time_add(&mut engine, size)?;
    println!("add_per_clip_at_{size}\t{} us", avg.as_micros());
    Ok(())
}

#[test]
#[ignore = "release-mode performance benchmark; run explicitly with --ignored"]
fn perf_bench_engine_hot_paths() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let large_dir = tempfile::tempdir()?;

    for size in [100usize, 1_000, LARGE] {
        let nested = dir.path().join(format!("add-{size}"));
        std::fs::create_dir_all(&nested)?;
        bench_add(size, &nested)?;
    }

    let mut engine = Engine::open(large_dir.path(), "bench")?;
    populate(&mut engine, LARGE)?;
    measure("status_count_at_5000", || {
        status_item_count(&engine)?;
        Ok(())
    })?;
    let (visible, matches) = count_and_resolve(&engine)?;
    println!("feed_at_5000\t{visible} visible items, {matches} reference matches");
    measure("resolve_ref_at_5000", || {
        count_and_resolve(&engine)?;
        Ok(())
    })?;
    Ok(())
}
