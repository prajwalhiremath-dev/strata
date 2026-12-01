//! Chapter 07 experiment: what compaction costs, and what it buys back.
//!
//! ```text
//! cargo run --release --example compaction_demo
//! ```
//!
//! - **Part 1, write amplification.** 200,000 keys written in random
//!   order with 100-byte values, then every key overwritten once. Run with
//!   compaction off, and on with level multipliers 4 and 10 (L1 scaled down
//!   to 1 MiB so the data spans several levels). Prints the
//!   bytes the user wrote, the bytes flushes and compactions wrote, and
//!   their ratio.
//! - **Part 2, read and space amplification.** Chapter 06's "5 overwrites"
//!   workload, with compaction off, on, and on followed by `compact()`.
//!   Prints entries examined per row in a full scan, the time for 10,000
//!   random gets, and bytes on disk per byte of live data.
//! - **Part 3, tombstones.** Every other key deleted, before and after
//!   `compact()`.
//! - **Part 4, the cost of running inline.** Latency of every put in
//!   Part 1, with compaction off and on.

use std::ops::Bound::Unbounded;
use std::path::Path;
use std::time::{Duration, Instant};

use strata::{CompactionOptions, Db, Options, Stats, SyncPolicy};

const MIB: f64 = 1024.0 * 1024.0;
const GETS: usize = 10_000;

/// A deterministic pseudo-random sequence (no extra dependency).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn key(i: u64) -> Vec<u8> {
    format!("user:{i:08}").into_bytes()
}

fn open(dir: &Path, memtable_size: usize, compaction: CompactionOptions) -> strata::Result<Db> {
    Db::open(
        dir,
        Options {
            memtable_size,
            sync: SyncPolicy::Never,
            compaction,
            ..Options::default()
        },
    )
}

fn off() -> CompactionOptions {
    CompactionOptions {
        auto: false,
        ..Default::default()
    }
}

/// Part 1's levels are scaled down (L1 = 1 MiB instead of 10 MiB), so its
/// ~20 MiB of live data spans several levels, as gigabytes would at the
/// default sizes.
fn with_multiplier(m: u64) -> CompactionOptions {
    CompactionOptions {
        level_multiplier: m,
        level1_size: 1 << 20,
        table_target_size: 256 << 10,
        ..Default::default()
    }
}

/// Tables per level, e.g. "0/4/18/-".
fn shape(s: &Stats) -> String {
    let deepest = (0..s.levels.len())
        .rev()
        .find(|&l| s.levels[l].tables > 0)
        .unwrap_or(0);
    (0..=deepest.max(1))
        .map(|l| s.levels[l].tables.to_string())
        .collect::<Vec<_>>()
        .join("/")
}

fn disk_bytes(s: &Stats) -> u64 {
    s.levels.iter().map(|l| l.bytes).sum()
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i].as_secs_f64() * 1e6
}

struct WriteRun {
    stats: Stats,
    user_bytes: u64,
    secs: f64,
    latencies: Vec<Duration>,
}

/// Part 1's workload: `n` keys in random order, then all overwritten once.
fn random_fill(dir: &Path, compaction: CompactionOptions, n: u64) -> strata::Result<WriteRun> {
    let db = open(dir, 4 << 20, compaction)?;
    let mut order: Vec<u64> = (0..n).collect();
    let mut r = Lcg(7);
    for i in (1..order.len()).rev() {
        order.swap(i, (r.next() % (i as u64 + 1)) as usize);
    }
    let value = [b'v'; 100];
    let mut latencies = Vec::with_capacity(2 * n as usize);
    let mut user_bytes = 0u64;
    let start = Instant::now();
    for _round in 0..2 {
        for &i in &order {
            let k = key(i);
            let t = Instant::now();
            db.put(&k, &value)?;
            latencies.push(t.elapsed());
            user_bytes += (k.len() + value.len()) as u64;
        }
    }
    db.flush()?;
    let secs = start.elapsed().as_secs_f64();
    latencies.sort();
    Ok(WriteRun {
        stats: db.stats(),
        user_bytes,
        secs,
        latencies,
    })
}

/// Part 2's measurements on an open database.
fn read_row(label: &str, db: &Db) -> strata::Result<()> {
    let mut it = db.iter(Unbounded, Unbounded)?;
    let (mut rows, mut live) = (0u64, 0u64);
    for row in &mut it {
        let (k, v) = row?;
        rows += 1;
        live += (k.len() + v.len()) as u64;
    }
    let mut r = Lcg(11);
    let start = Instant::now();
    for _ in 0..GETS {
        db.get(&key(r.next() % 100_000))?;
    }
    let gets_ms = start.elapsed().as_secs_f64() * 1000.0;
    let s = db.stats();
    println!(
        "{label:>16} {:>14} {:>8} {:>9} {:>9.2} {:>11.1} {:>8.2}",
        shape(&s),
        it.sources(),
        rows,
        it.entries_examined() as f64 / rows.max(1) as f64,
        gets_ms,
        disk_bytes(&s) as f64 / live.max(1) as f64,
    );
    Ok(())
}

fn read_header() {
    println!(
        "{:>16} {:>14} {:>8} {:>9} {:>9} {:>11} {:>8}",
        "case", "tables/level", "sources", "rows", "per row", "10k gets ms", "space"
    );
}

/// Chapter 06's workload: 100,000 keys, written once and overwritten 5 times.
fn five_overwrites(dir: &Path, compaction: CompactionOptions) -> strata::Result<Db> {
    let db = open(dir, 1 << 20, compaction)?;
    for round in 0..6 {
        for i in 0..100_000 {
            db.put(&key(i), format!("value-{round}-{i}").as_bytes())?;
        }
    }
    Ok(db)
}

fn main() -> strata::Result<()> {
    let root = tempfile::tempdir()?;
    let n = 200_000;

    println!("Part 1: {n} keys in random order with 100-byte values, then all overwritten once\n");
    println!(
        "{:>14} {:>9} {:>9} {:>12} {:>10} {:>14} {:>7}",
        "compaction", "user MiB", "flush MiB", "compact MiB", "write amp", "tables/level", "secs"
    );
    let mut runs = Vec::new();
    for (label, opts) in [
        ("off", off()),
        ("multiplier 4", with_multiplier(4)),
        ("multiplier 10", with_multiplier(10)),
    ] {
        let run = random_fill(&root.path().join(label.replace(' ', "")), opts, n)?;
        let s = &run.stats;
        println!(
            "{label:>14} {:>9.1} {:>9.1} {:>12.1} {:>10.2} {:>14} {:>7.2}",
            run.user_bytes as f64 / MIB,
            s.flush_bytes as f64 / MIB,
            s.compaction_bytes_written as f64 / MIB,
            (s.flush_bytes + s.compaction_bytes_written) as f64 / run.user_bytes as f64,
            shape(s),
            run.secs,
        );
        runs.push((label, run));
    }

    println!("\nPart 2: 100,000 keys overwritten 5 times (chapter 06's workload)\n");
    read_header();
    let db = five_overwrites(&root.path().join("p2-off"), off())?;
    read_row("off", &db)?;
    drop(db);
    let db = five_overwrites(&root.path().join("p2-on"), CompactionOptions::default())?;
    read_row("on", &db)?;
    db.compact()?;
    read_row("on + compact()", &db)?;

    println!("\nPart 3: the same database, every other key deleted\n");
    read_header();
    for i in (0..100_000).step_by(2) {
        db.delete(&key(i))?;
    }
    db.flush()?;
    read_row("deleted 1/2", &db)?;
    db.compact()?;
    read_row("+ compact()", &db)?;
    drop(db);

    println!("\nPart 4: latency of each put in Part 1\n");
    println!(
        "{:>14} {:>9} {:>9} {:>11} {:>11}",
        "compaction", "p50 µs", "p99 µs", "p99.99 µs", "max µs"
    );
    for (label, run) in &runs {
        let l = &run.latencies;
        println!(
            "{label:>14} {:>9.1} {:>9.1} {:>11.1} {:>11.1}",
            percentile(l, 0.5),
            percentile(l, 0.99),
            percentile(l, 0.9999),
            percentile(l, 1.0),
        );
    }
    Ok(())
}
