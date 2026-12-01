# strata

An embedded key-value storage engine in Rust, built from scratch on a **log-structured merge-tree (LSM)**: the same family of designs behind LevelDB, RocksDB and Cassandra. It's a library you link into your program, not a server.

I'm building it in small milestones. Each milestone has its own code, tests and a learning chapter that explains what the layer does, why it's designed that way, and which alternatives were rejected.

> **Status:** milestone 7 of 11. Durable writes through a checksummed write-ahead log, full memtables flushed to sorted tables (SSTables) with a bloom filter each, and a **manifest** that records which tables are live, so every change to the file set commits in one atomic step. Crash recovery is tested at every filesystem step of a first-ever open, a normal open, a flush, a compaction and a manifest rotation. Range reads **stream** through a k-way merging iterator over a snapshot fixed at creation. **Leveled compaction** merges tables down levels 1–6 after each flush, dropping shadowed versions and tombstones, so reads touch one table per level and old versions stop piling up on disk. Next: background threads, snapshots and group commit. See the [milestone table](docs/specs/2026-11-18-lsm-engine-design.md#8-milestones-each-ends-at-a-stop-point).

![strata architecture](docs/specs/strata-architecture.svg)

## Where to read

| | |
|---|---|
| [Design](docs/specs/2026-11-18-lsm-engine-design.md) | goals, architecture, testing and benchmark strategy |
| [Learning chapters](docs/learn/) | one chapter per milestone: what, why, alternatives, how real systems do it |
| [Interview notes](docs/interview/) | questions and answers per chapter |

## Quick look

```rust
use std::ops::Bound;
use strata::{Db, Options, WriteBatch};

let db = Db::open("my-data", Options::default())?; // recovers after a crash
db.put(b"user:1", b"alice")?;

let mut batch = WriteBatch::new();
batch.put(b"x", b"1").put(b"y", b"1"); // applied atomically
db.write(batch)?;

assert_eq!(db.get(b"user:1")?, Some(b"alice".to_vec()));

// Streams rows in key order, as of this moment; later writes aren't seen.
for row in db.iter(Bound::Included(b"user:"), Bound::Unbounded)? {
    let (key, value) = row?;
}

// Compaction runs after flushes; this merges everything into one level now.
db.compact()?;
println!("tables per level: {:?}", db.stats().levels.map(|l| l.tables));
```

## Build and test

```bash
cargo test
cargo run --release --example write_patterns   # chapter 00 experiment
cargo run --release --example crash_demo -- write /tmp/strata-demo always   # chapter 02: kill -9 it, then `verify`
cargo run --release --example sst_layout                                     # chapter 03: restart interval vs file size
cargo run --release --example bloom_demo                                     # chapter 04: filter size vs false positives, flushes
cargo run --release --example manifest_demo                                  # chapter 05: manifest edits, walking a flush's commit point
cargo run --release --example scan_demo                                      # chapter 06: entries a scan passes over per row, streaming
cargo run --release --example compaction_demo                                # chapter 07: write, read and space amplification, inline latency
```

Database directories from before milestone 5 (no `CURRENT` file) are refused with "CURRENT is missing". There's no migration, so remove an old demo directory before reusing it: `rm -rf /tmp/strata-demo`.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
