//! Model-based test: strata must behave exactly like a `BTreeMap`.
//!
//! proptest generates random sequences of operations, runs them against both
//! strata and a plain `BTreeMap` (the "model" or "oracle"), and checks every
//! read returns the same answer. When it finds a failing sequence it
//! *shrinks* it to the smallest sequence that still fails.
//!
//! Milestone 2 added Reopen and Crash, milestone 4 Flush and a tiny memtable
//! (so writes flush to tables constantly), milestone 6 iterators that stay
//! open across writes and flushes, milestone 7 compaction (tiny level sizes,
//! plus a manual `Compact`); later milestones add more (Snapshot, ...), so every new layer is tested against the same simple
//! truth.

use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included};

use proptest::prelude::*;
use std::sync::Arc;

use strata::fs::SimFs;
use strata::{CompactionOptions, Db, Options, SyncPolicy, WriteBatch};

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Debug, Clone)]
enum Op {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Get(Vec<u8>),
    /// Scan the half-open range [start, end).
    Scan(Vec<u8>, Vec<u8>),
    /// `None` value = delete.
    Batch(Vec<(Vec<u8>, Option<Vec<u8>>)>),
    /// Close and reopen the database.
    Reopen,
    /// Power loss (drop everything unsynced, and keep an arbitrary subset of
    /// unsynced directory changes, seeded), then reopen. With
    /// `SyncPolicy::Always` every acknowledged write must survive.
    Crash(u64),
    /// Write the memtable to an L0 table now.
    Flush,
    /// Open an iterator over everything and remember the model as it is
    /// now (replacing any iterator already open).
    IterStart,
    /// Drain the open iterator: it must return the model as it was at
    /// `IterStart`, whatever happened since.
    IterDrain,
    /// Merge everything into one level.
    Compact,
}

/// Tiny key alphabet (1–3 bytes from a..=e) so the same keys are hit often:
/// overwrites and delete-then-put are where bugs live.
fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(b'a'..=b'e', 1..=3)
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..=8)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (key(), value()).prop_map(|(k, v)| Op::Put(k, v)),
        2 => key().prop_map(Op::Delete),
        3 => key().prop_map(Op::Get),
        1 => (key(), key()).prop_map(|(a, b)| Op::Scan(a, b)),
        1 => proptest::collection::vec((key(), proptest::option::of(value())), 0..6)
            .prop_map(Op::Batch),
        1 => Just(Op::Reopen),
        1 => any::<u64>().prop_map(Op::Crash),
        1 => Just(Op::Flush),
        1 => Just(Op::IterStart),
        1 => Just(Op::IterDrain),
        1 => Just(Op::Compact),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn db_matches_btreemap(ops in proptest::collection::vec(op(), 1..200)) {
        let fs = SimFs::new();
        let open = || {
            // 256 bytes: a flush every dozen or so writes. Compaction sizes
            // to match, so data reaches several levels and every compaction
            // writes several outputs. The manifest refuses an overlapping
            // L1+ edit, so a bad compaction fails the op loudly.
            let opts = Options {
                sync: SyncPolicy::Always,
                memtable_size: 256,
                compaction: CompactionOptions {
                    l0_trigger: 2,
                    level1_size: 512,
                    level_multiplier: 2,
                    table_target_size: 256,
                    ..Default::default()
                },
                ..Options::default()
            };
            Db::open_with_fs("/model", opts, Arc::new(fs.clone())).unwrap()
        };
        let mut db = open();
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut open_iter: Option<(strata::DbIter, Model)> = None;

        for op in ops {
            match op {
                Op::Reopen => {
                    open_iter = None; // its database is about to close
                    db.close().unwrap();
                    db = open();
                }
                Op::Crash(seed) => {
                    open_iter = None; // a crash kills its file handles
                    fs.crash_reordered(seed);
                    db = open();
                }
                Op::IterStart => {
                    let it = db.iter(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded).unwrap();
                    open_iter = Some((it, model.clone()));
                }
                Op::IterDrain => {
                    if let Some((it, at_start)) = open_iter.take() {
                        let got: Vec<_> = it.collect::<strata::Result<_>>().unwrap();
                        let want: Vec<_> = at_start.into_iter().collect();
                        prop_assert_eq!(got, want, "iterator drained after later writes");
                    }
                }
                Op::Flush => db.flush().unwrap(),
                Op::Compact => db.compact().unwrap(),
                Op::Put(k, v) => {
                    db.put(&k, &v).unwrap();
                    model.insert(k, v);
                }
                Op::Delete(k) => {
                    db.delete(&k).unwrap();
                    model.remove(&k);
                }
                Op::Get(k) => {
                    prop_assert_eq!(db.get(&k).unwrap(), model.get(&k).cloned(), "get {:?}", k);
                }
                Op::Scan(a, b) => {
                    let got = db.scan(Included(&a[..]), Excluded(&b[..])).unwrap();
                    let want: Vec<_> = if a < b {
                        model.range(a.clone()..b.clone()).map(|(k, v)| (k.clone(), v.clone())).collect()
                    } else {
                        Vec::new() // empty or reversed range
                    };
                    prop_assert_eq!(got, want, "scan [{:?}, {:?})", a, b);
                }
                Op::Batch(entries) => {
                    let mut batch = WriteBatch::new();
                    for (k, v) in &entries {
                        match v {
                            Some(v) => { batch.put(k, v); }
                            None => { batch.delete(k); }
                        }
                    }
                    db.write(batch).unwrap();
                    for (k, v) in entries {
                        match v {
                            Some(v) => { model.insert(k, v); }
                            None => { model.remove(&k); }
                        }
                    }
                }
            }
        }

        // Final full comparison.
        let everything = db.scan(std::ops::Bound::Unbounded, std::ops::Bound::Unbounded).unwrap();
        let want: Vec<_> = model.into_iter().collect();
        prop_assert_eq!(everything, want);
    }
}
