//! Chapter 06 experiment: what a range scan pays for old versions, and what
//! streaming buys.
//!
//! ```text
//! cargo run --release --example scan_demo
//! ```
//!
//! Part 1 writes 100,000 keys, then overwrites every key 0, 2 or 5 more
//! times, with a 1 MiB memtable (so the versions land in many L0 tables).
//! It scans everything and prints how many internal entries the merge
//! passed over for each row it returned.
//!
//! Part 2 deletes every other key and scans again: the tombstones and the
//! values they hide are passed over too.
//!
//! Part 3 compares the time to the first row of `iter()` with the time to
//! collect the whole `scan()`.

use std::ops::Bound::Unbounded;
use std::path::Path;
use std::time::Instant;

use strata::{Db, Options, SyncPolicy};

const N: u32 = 100_000;

fn key(i: u32) -> Vec<u8> {
    format!("user:{i:08}").into_bytes()
}

fn open(dir: &Path) -> strata::Result<Db> {
    Db::open(
        dir,
        Options {
            memtable_size: 1 << 20,
            sync: SyncPolicy::Never,
            // Chapter 06 measures what piles up *without* compaction, so
            // its numbers still reproduce. compaction_demo (chapter 07)
            // runs the same workload with it.
            compaction: strata::CompactionOptions {
                auto: false,
                ..Default::default()
            },
            ..Options::default()
        },
    )
}

fn tables(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().ends_with(".sst"))
                .count()
        })
        .unwrap_or(0)
}

/// Write every key once, then `overwrites` more times.
fn fill(db: &Db, overwrites: u32) -> strata::Result<()> {
    for round in 0..=overwrites {
        for i in 0..N {
            db.put(&key(i), format!("value-{round}-{i}").as_bytes())?;
        }
    }
    Ok(())
}

fn scan_row(label: &str, db: &Db, dir: &Path) -> strata::Result<()> {
    let start = Instant::now();
    let mut it = db.iter(Unbounded, Unbounded)?;
    let mut rows = 0u64;
    for row in &mut it {
        row?;
        rows += 1;
    }
    let elapsed = start.elapsed();
    let examined = it.entries_examined();
    println!(
        "{label:>12} {:>7} {:>8} {:>8} {:>10} {:>9.2} {:>9.1}",
        tables(dir),
        it.sources(),
        rows,
        examined,
        examined as f64 / rows.max(1) as f64,
        elapsed.as_secs_f64() * 1000.0,
    );
    Ok(())
}

fn header() {
    println!(
        "{:>12} {:>7} {:>8} {:>8} {:>10} {:>9} {:>9}",
        "case", "tables", "sources", "rows", "examined", "per row", "ms"
    );
}

fn main() -> strata::Result<()> {
    let root = tempfile::tempdir()?;

    println!("Part 1: {N} keys, each overwritten 0, 2 or 5 times, full scan\n");
    header();
    for overwrites in [0, 2, 5] {
        let dir = root.path().join(format!("ow{overwrites}"));
        let db = open(&dir)?;
        fill(&db, overwrites)?;
        scan_row(&format!("{overwrites} overwrites"), &db, &dir)?;
    }

    println!("\nPart 2: the 0-overwrite database, every other key deleted\n");
    header();
    let dir = root.path().join("ow0");
    let db = open(&dir)?;
    for i in (0..N).step_by(2) {
        db.delete(&key(i))?;
    }
    scan_row("deleted 1/2", &db, &dir)?;
    db.close()?;
    drop(db);

    println!("\nPart 3: first row from iter() vs the whole scan() collected\n");
    let dir = root.path().join("stream");
    let db = open(&dir)?;
    fill(&db, 0)?;
    let start = Instant::now();
    let first = db.iter(Unbounded, Unbounded)?.next().transpose()?;
    let to_first = start.elapsed();
    let start = Instant::now();
    let all = db.scan(Unbounded, Unbounded)?;
    let to_all = start.elapsed();
    assert_eq!(first.as_ref(), all.first());
    println!(
        "first row: {:>9.1} µs\nfull scan: {:>9.1} µs  ({} rows, {:.0}x longer)",
        to_first.as_secs_f64() * 1e6,
        to_all.as_secs_f64() * 1e6,
        all.len(),
        to_all.as_secs_f64() / to_first.as_secs_f64(),
    );
    Ok(())
}
