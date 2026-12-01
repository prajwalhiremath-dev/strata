//! Compaction through the public API.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::Unbounded;
use std::path::Path;
use std::sync::Arc;

use strata::fs::{FileSystem, SimFs};
use strata::version::read_manifest;
use strata::{CompactionOptions, Db, Error, Options, Stats, SyncPolicy};

const DIR: &str = "/db";
type Model = BTreeMap<Vec<u8>, Vec<u8>>;
type Rows = Vec<(Vec<u8>, Vec<u8>)>;

fn open_with(fs: &SimFs, o: Options) -> strata::Result<Db> {
    Db::open_with_fs(Path::new(DIR), o, Arc::new(fs.clone()))
}

/// Tiny sizes, so a few thousand writes reach several levels and every
/// compaction writes several outputs.
fn small() -> Options {
    Options {
        memtable_size: 1024,
        compaction: CompactionOptions {
            l0_trigger: 2,
            level1_size: 4096,
            level_multiplier: 2,
            table_target_size: 1024,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn manual_only() -> Options {
    let mut o = small();
    o.compaction.auto = false;
    o
}

fn key(i: u64) -> Vec<u8> {
    format!("key{i:05}").into_bytes()
}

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

/// `n` random puts and deletes over 500 keys, applied to `db` and `model`.
fn random_writes(db: &Db, model: &mut Model, n: usize, seed: u64) {
    let mut r = Lcg(seed);
    for _ in 0..n {
        let k = key(r.next() % 500);
        if r.next().is_multiple_of(5) {
            db.delete(&k).unwrap();
            model.remove(&k);
        } else {
            let v = format!("v{}", r.next()).into_bytes();
            db.put(&k, &v).unwrap();
            model.insert(k, v);
        }
    }
}

fn all(db: &Db) -> Rows {
    db.scan(Unbounded, Unbounded).unwrap()
}

fn check(db: &Db, model: &Model) {
    assert_eq!(all(db), model.clone().into_iter().collect::<Vec<_>>());
    for i in 0..500 {
        assert_eq!(
            db.get(&key(i)).unwrap(),
            model.get(&key(i)).cloned(),
            "key {i}"
        );
    }
}

fn sst_files(fs: &SimFs) -> BTreeSet<String> {
    fs.list(Path::new(DIR))
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".sst"))
        .collect()
}

fn total_tables(s: &Stats) -> usize {
    s.levels.iter().map(|l| l.tables).sum()
}

fn non_empty_levels(s: &Stats) -> Vec<usize> {
    (0..s.levels.len())
        .filter(|&l| s.levels[l].tables > 0)
        .collect()
}

#[test]
fn options_validated_at_open() {
    let bad: Vec<(&str, Options)> = vec![
        (
            "l0_trigger",
            Options {
                compaction: CompactionOptions {
                    l0_trigger: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        (
            "level1_size",
            Options {
                compaction: CompactionOptions {
                    level1_size: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        (
            "level_multiplier",
            Options {
                compaction: CompactionOptions {
                    level_multiplier: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        (
            "table_target_size",
            Options {
                compaction: CompactionOptions {
                    table_target_size: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        (
            "max_manifest_size",
            Options {
                max_manifest_size: 0,
                ..Default::default()
            },
        ),
    ];
    for (what, o) in bad {
        let fs = SimFs::new();
        let err = open_with(&fs, o)
            .err()
            .unwrap_or_else(|| panic!("{what} accepted"));
        assert!(
            matches!(&err, Error::InvalidArgument(m) if m.contains(what)),
            "{what}: {err:?}"
        );
    }
    open_with(&SimFs::new(), Options::default()).unwrap();
}

#[test]
fn l0_stays_bounded() {
    let fs = SimFs::new();
    let db = open_with(&fs, small()).unwrap();
    let mut model = Model::new();
    random_writes(&db, &mut model, 5000, 1);
    let s = db.stats();
    assert!(s.levels[0].tables < 2, "{s:?}");
    assert!(non_empty_levels(&s).iter().any(|&l| l >= 2), "{s:?}");
    assert!(s.compactions > 0);
    check(&db, &model);
}

#[test]
fn levels_hold_their_targets() {
    let fs = SimFs::new();
    let db = open_with(&fs, small()).unwrap();
    let mut model = Model::new();
    random_writes(&db, &mut model, 5000, 2);
    let s = db.stats();
    for l in 1..6 {
        let target = 4096u64 << (l - 1);
        assert!(s.levels[l].bytes < target, "L{l} over target: {s:?}");
    }
}

#[test]
fn compact_moves_everything_to_one_level() {
    let fs = SimFs::new();
    let db = open_with(&fs, small()).unwrap();
    let mut model = Model::new();
    for round in 0..5 {
        for i in 0..500 {
            let v = format!("r{round}").into_bytes();
            db.put(&key(i), &v).unwrap();
            model.insert(key(i), v);
        }
    }
    for i in (0..500).step_by(2) {
        db.delete(&key(i)).unwrap();
        model.remove(&key(i));
    }
    db.compact().unwrap();
    let s = db.stats();
    assert_eq!(non_empty_levels(&s).len(), 1, "{s:?}");
    let mut it = db.iter(Unbounded, Unbounded).unwrap();
    let rows = it.by_ref().count() as u64;
    assert_eq!(rows, 250);
    assert_eq!(it.entries_examined(), rows, "no dead entries left");
    check(&db, &model);
    assert_eq!(sst_files(&fs).len(), total_tables(&s), "no leftover tables");
}

#[test]
fn trivial_move_rewrites_nothing() {
    let fs = SimFs::new();
    let db = open_with(&fs, small()).unwrap();
    for i in 0..3000 {
        db.put(&key(i), b"sequential").unwrap();
    }
    assert!(db.stats().trivial_moves > 0, "{:?}", db.stats());
    // Some edit moved a table one level down under the same number.
    let current = fs.read(&Path::new(DIR).join("CURRENT")).unwrap();
    let name = String::from_utf8(current).unwrap();
    let edits = read_manifest(&fs, &Path::new(DIR).join(name.trim())).unwrap();
    let moved = edits.iter().any(|e| {
        e.new_files
            .iter()
            .any(|(l, m)| *l > 0 && e.deleted_files.contains(&(l - 1, m.number)))
    });
    assert!(moved, "no edit moves a table under the same number");
    for i in (0..3000).step_by(97) {
        assert_eq!(db.get(&key(i)).unwrap(), Some(b"sequential".to_vec()));
    }
    // A table moved under its old number reopens at its new level.
    db.flush().unwrap();
    let levels = db.stats().levels;
    db.close().unwrap();
    drop(db);
    let db = open_with(&fs, small()).unwrap();
    assert_eq!(db.stats().levels, levels);
    for i in (0..3000).step_by(97) {
        assert_eq!(db.get(&key(i)).unwrap(), Some(b"sequential".to_vec()));
    }
}

#[test]
fn reopen_after_compaction() {
    let fs = SimFs::new();
    let db = open_with(&fs, small()).unwrap();
    let mut model = Model::new();
    random_writes(&db, &mut model, 3000, 3);
    db.flush().unwrap();
    let before = db.stats().levels;
    db.close().unwrap();
    drop(db);
    let db = open_with(&fs, small()).unwrap();
    assert_eq!(db.stats().levels, before);
    check(&db, &model);
}

#[test]
fn iterator_survives_compaction() {
    let fs = SimFs::new();
    let db = open_with(&fs, small()).unwrap();
    let mut model = Model::new();
    random_writes(&db, &mut model, 500, 4);
    db.flush().unwrap();
    let snapshot = model.clone();
    let held = sst_files(&fs);
    assert_eq!(held.len(), total_tables(&db.stats()), "no leftovers before");
    let it = db.iter(Unbounded, Unbounded).unwrap();
    let before = db.stats().compactions;
    random_writes(&db, &mut model, 3000, 5);
    assert!(db.stats().compactions > before, "no compaction ran");
    let on_disk = sst_files(&fs);
    assert!(held.is_subset(&on_disk), "an iterator's table was deleted");
    assert!(
        on_disk.len() > total_tables(&db.stats()),
        "inputs kept for the iterator"
    );
    let rows: Vec<_> = it.map(|r| r.unwrap()).collect();
    assert_eq!(rows, snapshot.into_iter().collect::<Vec<_>>());
    // Iterator gone: the next flush deletes what only it was holding.
    db.put(b"after", b"x").unwrap();
    db.flush().unwrap();
    assert_eq!(sst_files(&fs).len(), total_tables(&db.stats()));
    assert!(!held.is_subset(&sst_files(&fs)));
}

/// Data from `manual_only` writes spread over many L0 tables.
fn compactable(fs: &SimFs) -> (Db, Rows) {
    let db = open_with(fs, manual_only()).unwrap();
    let mut model = Model::new();
    random_writes(&db, &mut model, 400, 6);
    let expected = all(&db);
    (db, expected)
}

#[test]
fn crash_at_every_step_of_a_compaction() {
    for n in 0.. {
        assert!(n < 10_000, "compaction never finished");
        let crashes: [&dyn Fn(&SimFs); 4] = [
            &|fs| fs.crash(),
            &|fs| fs.crash_reordered(n as u64),
            &|fs| fs.crash_reordered(n as u64 + 1000),
            &|fs| fs.crash_reordered(n as u64 + 2000),
        ];
        let mut finished = false;
        for crash in crashes {
            let fs = SimFs::new();
            let (db, expected) = compactable(&fs);
            fs.kill_after(n);
            finished = db.compact().is_ok();
            crash(&fs);
            drop(db);
            let db = open_with(&fs, manual_only())
                .unwrap_or_else(|e| panic!("step {n}: reopen failed: {e:?}"));
            assert_eq!(
                all(&db),
                expected,
                "after dying at step {n} of a compaction"
            );
            assert_eq!(
                sst_files(&fs).len(),
                total_tables(&db.stats()),
                "step {n}: a table outside the manifest survived open"
            );
        }
        if finished {
            break;
        }
    }
}

#[test]
fn failed_compaction_does_not_poison() {
    let fs = SimFs::new();
    let db = open_with(&fs, manual_only()).unwrap();
    for i in 0..20 {
        db.put(&key(i), b"old").unwrap();
    }
    db.flush().unwrap();
    db.close().unwrap();
    drop(db);
    let damaged = sst_files(&fs).into_iter().next().unwrap();
    fs.corrupt_byte(&Path::new(DIR).join(&damaged), 10);

    let db = open_with(&fs, small()).unwrap();
    let mut i = 1000;
    let err = loop {
        match db.put(&key(i), b"new") {
            Ok(()) => i += 1,
            Err(e) => break e,
        }
        assert!(i < 2000, "no compaction read the damaged table");
    };
    assert!(matches!(err, Error::Corruption(_)), "{err:?}");
    assert_eq!(
        db.get(&key(i)).unwrap(),
        None,
        "the failed write wasn't applied"
    );
    db.put(b"later", b"ok").unwrap();
    assert_eq!(db.get(b"later").unwrap(), Some(b"ok".to_vec()));
    assert_eq!(db.get(&key(1000)).unwrap(), Some(b"new".to_vec()));
    assert_eq!(
        sst_files(&fs).len(),
        total_tables(&db.stats()),
        "no output left over"
    );
}

#[test]
fn failed_manifest_append_poisons() {
    let fs = SimFs::new();
    let (db, _) = compactable(&fs);
    db.flush().unwrap();
    fs.fail_next_append_to("MANIFEST-");
    assert!(matches!(db.compact(), Err(Error::Io(_))));
    assert!(matches!(db.put(b"x", b"y"), Err(Error::Poisoned(_))));
}

#[test]
fn reads_never_miss_during_compaction() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fs = SimFs::new();
    let o = Options {
        sync: SyncPolicy::Never,
        ..small()
    };
    let db = open_with(&fs, o).unwrap();
    db.put(b"k", &0u64.to_be_bytes()).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (db, stop) = (db.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut last = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let v = db
                        .get(b"k")
                        .unwrap()
                        .expect("k vanished during a compaction");
                    let v = u64::from_be_bytes(v.try_into().unwrap());
                    assert!(v >= last, "went back from {last} to {v}");
                    last = v;
                }
            })
        })
        .collect();
    let pad = [0u8; 100];
    for i in 1..=20_000u64 {
        let mut batch = strata::WriteBatch::new();
        batch.put(b"k", &i.to_be_bytes()).put(&key(i % 500), &pad);
        db.write(batch).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().expect("a reader saw k missing or going backwards");
    }
    assert!(db.stats().compactions > 10);
}

#[test]
fn failed_compaction_removes_its_outputs() {
    let fs = SimFs::new();
    let o = Options {
        memtable_size: 64 * 1024,
        compaction: CompactionOptions {
            auto: false,
            table_target_size: 1024,
            ..Default::default()
        },
        ..Default::default()
    };
    let db = open_with(&fs, o.clone()).unwrap();
    for i in 0..400 {
        db.put(&key(i), &[b'x'; 100]).unwrap();
    }
    db.flush().unwrap();
    db.put(b"zzz", b"newer").unwrap();
    db.flush().unwrap();
    let before = sst_files(&fs);
    assert_eq!(before.len(), 2);
    // Damage a block in the middle of the big table: the merge has
    // already written several outputs when it reaches it.
    let big = before
        .iter()
        .max_by_key(|n| fs.file_len(&Path::new(DIR).join(n.as_str())).unwrap())
        .unwrap();
    let path = Path::new(DIR).join(big.as_str());
    let len = fs.file_len(&path).unwrap();
    fs.corrupt_byte(&path, len / 3);

    let err = db.compact().expect_err("the damaged block is read");
    assert!(matches!(err, Error::Corruption(_)), "{err:?}");
    assert_eq!(
        sst_files(&fs),
        before,
        "outputs written before the error are removed"
    );
    db.put(b"after", b"ok").unwrap();
    assert_eq!(
        db.get(b"after").unwrap(),
        Some(b"ok".to_vec()),
        "not poisoned"
    );
}
