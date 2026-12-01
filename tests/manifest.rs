//! The manifest decides which files are live (milestone 5).
//!
//! A table the manifest doesn't list is an orphan, however valid it looks.
//! A table it lists must be there, intact. `CURRENT` must exist whenever
//! data does, and must name a real manifest.

use std::collections::BTreeSet;
use std::ops::Bound::Unbounded;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use strata::fs::{FileSystem, SimFs};
use strata::version::read_manifest;
use strata::{Db, Error, Options};

const DIR: &str = "/db";

fn path(name: &str) -> PathBuf {
    Path::new(DIR).join(name)
}

fn open(fs: &SimFs) -> strata::Result<Db> {
    Db::open_with_fs(DIR, Options::default(), Arc::new(fs.clone()))
}

fn close(db: Db) {
    db.close().unwrap();
}

fn all(db: &Db) -> Vec<(Vec<u8>, Vec<u8>)> {
    db.scan(Unbounded, Unbounded).unwrap()
}

fn names(fs: &SimFs) -> Vec<String> {
    fs.list(Path::new(DIR)).unwrap()
}

fn with_suffix(fs: &SimFs, suffix: &str) -> Vec<String> {
    names(fs)
        .into_iter()
        .filter(|n| n.ends_with(suffix))
        .collect()
}

fn current_manifest(fs: &SimFs) -> String {
    let bytes = fs.read(&path("CURRENT")).unwrap();
    String::from_utf8(bytes).unwrap().trim_end().to_string()
}

/// The number in "000007.log", "000007.sst" or "MANIFEST-000007".
fn number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("MANIFEST-").unwrap_or(name);
    digits.get(..6)?.parse().ok()
}

fn corruption_message<T>(r: strata::Result<T>) -> String {
    match r {
        Err(Error::Corruption(m)) => m,
        Err(e) => panic!("expected Corruption, got {e:?}"),
        Ok(_) => panic!("expected Corruption, got Ok"),
    }
}

/// A database with two tables (k1 in one, k2 in the other) and k3 in the log.
fn two_tables(fs: &SimFs) {
    let db = open(fs).unwrap();
    db.put(b"k1", b"v1").unwrap();
    db.flush().unwrap();
    db.put(b"k2", b"v2").unwrap();
    db.flush().unwrap();
    db.put(b"k3", b"v3").unwrap();
    close(db);
}

#[test]
fn orphan_table_is_ignored_and_deleted() {
    let fs = SimFs::new();
    two_tables(&fs);
    // A perfectly valid table holding k1, under a number nothing lists.
    let first = with_suffix(&fs, ".sst")[0].clone();
    fs.copy_file(&path(&first), &path("000090.sst"));

    let db = open(&fs).unwrap();
    db.delete(b"k1").unwrap();
    db.flush().unwrap();
    close(db);
    let db = open(&fs).unwrap();
    assert_eq!(
        db.get(b"k1").unwrap(),
        None,
        "the orphan's copy never came back"
    );
    assert!(
        !names(&fs).contains(&"000090.sst".to_string()),
        "and it's gone"
    );
    assert_eq!(db.get(b"k2").unwrap(), Some(b"v2".to_vec()));
}

#[test]
fn listed_table_missing_is_corruption() {
    let fs = SimFs::new();
    two_tables(&fs);
    let victim = with_suffix(&fs, ".sst")[0].clone();
    fs.remove(&path(&victim)).unwrap();
    let msg = corruption_message(open(&fs));
    assert!(msg.contains(&victim), "{msg}");
}

#[test]
fn listed_table_wrong_size_is_corruption() {
    let fs = SimFs::new();
    two_tables(&fs);
    let victim = with_suffix(&fs, ".sst")[0].clone();
    let mut bytes = fs.read(&path(&victim)).unwrap();
    bytes.pop();
    fs.create(&path(&victim)).unwrap().append(&bytes).unwrap();
    let msg = corruption_message(open(&fs));
    assert!(msg.contains("size"), "{msg}");
}

#[test]
fn missing_current_with_data_is_corruption() {
    let fs = SimFs::new();
    two_tables(&fs);
    fs.remove(&path("CURRENT")).unwrap();
    let msg = corruption_message(open(&fs));
    assert!(msg.contains("CURRENT is missing"), "{msg}");
    assert!(
        !with_suffix(&fs, ".sst").is_empty(),
        "nothing was deleted while refusing"
    );
}

#[test]
fn m4_directory_is_rejected() {
    // What milestone 4 left on disk: a log and a table, no manifest.
    let fs = SimFs::new();
    fs.create_dir_all(Path::new(DIR)).unwrap();
    for name in ["000001.log", "000002.sst"] {
        let mut f = fs.create(&path(name)).unwrap();
        f.append(b"x").unwrap();
        f.sync().unwrap();
    }
    fs.sync_dir(Path::new(DIR)).unwrap();
    let msg = corruption_message(open(&fs));
    assert!(msg.contains("CURRENT is missing"), "{msg}");
}

#[test]
fn stray_files_from_a_crashed_first_open_are_cleaned() {
    let fs = SimFs::new();
    fs.create_dir_all(Path::new(DIR)).unwrap();
    for name in ["MANIFEST-000001", "MANIFEST-000004", "CURRENT.tmp"] {
        let mut f = fs.create(&path(name)).unwrap();
        f.append(b"half-written").unwrap();
        f.sync().unwrap();
    }
    fs.sync_dir(Path::new(DIR)).unwrap();
    let db = open(&fs).unwrap();
    assert!(all(&db).is_empty());
    let left = names(&fs);
    assert!(!left.contains(&"CURRENT.tmp".to_string()), "{left:?}");
    let manifests = left.iter().filter(|n| n.starts_with("MANIFEST-")).count();
    assert_eq!(manifests, 1, "{left:?}");
    assert!(
        number(&current_manifest(&fs)).unwrap() > 4,
        "no number reused"
    );
}

#[test]
fn current_naming_missing_manifest_is_corruption() {
    let fs = SimFs::new();
    two_tables(&fs);
    let manifest = current_manifest(&fs);
    fs.remove(&path(&manifest)).unwrap();
    let msg = corruption_message(open(&fs));
    assert!(msg.contains(&manifest), "{msg}");
}

#[test]
fn damaged_manifest_is_corruption() {
    let fs = SimFs::new();
    two_tables(&fs);
    // Not rotated since the two flushes: snapshot + 2 edits. Damage the
    // first (the snapshot), so valid edits follow it.
    let manifest = current_manifest(&fs);
    assert_eq!(read_manifest(&fs, &path(&manifest)).unwrap().len(), 3);
    fs.corrupt_byte(&path(&manifest), 10);
    assert!(corruption_message(open(&fs)).contains("damaged"));
}

/// Damage to the manifest's *last* edit looks exactly like a torn write. If
/// that edit had committed a flush, its old log is gone, and the manifest
/// (missing that edit) now names a log that doesn't exist: caught.
#[test]
fn damaged_last_edit_of_a_committed_flush_is_corruption() {
    let fs = SimFs::new();
    two_tables(&fs);
    let manifest = current_manifest(&fs);
    let len = fs.file_len(&path(&manifest)).unwrap();
    fs.corrupt_byte(&path(&manifest), len - 2); // inside the last edit
    let msg = corruption_message(open(&fs));
    assert!(msg.contains("missing"), "{msg}");
}

#[test]
fn torn_manifest_tail_opens() {
    let fs = SimFs::new();
    two_tables(&fs);
    let db = open(&fs).unwrap();
    let expected = all(&db);
    close(db);
    // Half of a record: a header that promises more than follows.
    let manifest = current_manifest(&fs);
    let mut bytes = fs.read(&path(&manifest)).unwrap();
    bytes.extend_from_slice(&[0x12, 0x34, 0x56, 0x78, 40, 0, 1, 9, 9]);
    fs.create(&path(&manifest)).unwrap().append(&bytes).unwrap();
    let db = open(&fs).unwrap();
    assert_eq!(all(&db), expected);
}

#[test]
fn file_numbers_never_reused() {
    // Find a step at which an open dies with its new manifest durable but
    // CURRENT not yet pointing at it: orphans numbered above the old
    // manifest's counter survive the crash.
    for n in 0.. {
        assert!(n < 1000, "no such step");
        let fs = SimFs::new();
        two_tables(&fs);
        fs.kill_after(n);
        let finished = open(&fs).is_ok();
        fs.crash();
        let manifests: Vec<String> = names(&fs)
            .into_iter()
            .filter(|m| m.starts_with("MANIFEST-"))
            .collect();
        if manifests.len() < 2 {
            assert!(!finished, "the open finished without a step like that");
            continue;
        }
        let before: BTreeSet<String> = names(&fs).into_iter().collect();
        let highest = before.iter().filter_map(|m| number(m)).max().unwrap();
        let _db = open(&fs).unwrap();
        // A reused number would give a name that's already in `before`, so
        // check the numbers this open chose: its manifest and its log.
        let manifest = current_manifest(&fs);
        let log = with_suffix(&fs, ".log").pop().unwrap();
        for chosen in [&manifest, &log] {
            assert!(
                number(chosen).unwrap() > highest,
                "{chosen} reuses a number (highest before was {highest}; {before:?})"
            );
        }
        return;
    }
}

/// For every step of a database's very first open: die there, crash
/// (plain, then reordered), and open again. The second open always works,
/// and finds an empty database.
#[test]
fn crash_at_every_step_of_first_open() {
    for n in 0.. {
        assert!(n < 1000, "first open never finished");
        let mut finished = false;
        for seed in [None, Some(0), Some(1), Some(2), Some(3)] {
            let fs = SimFs::new();
            fs.kill_after(n);
            finished = open(&fs).is_ok();
            match seed {
                None => fs.crash(),
                Some(s) => fs.crash_reordered(n as u64 * 7 + s),
            }
            let db = open(&fs)
                .unwrap_or_else(|e| panic!("step {n}, seed {seed:?}: reopen failed: {e:?}"));
            assert!(all(&db).is_empty());
            db.put(b"k", b"v").unwrap();
            close(db);
            let db = open(&fs).unwrap();
            assert_eq!(db.get(b"k").unwrap(), Some(b"v".to_vec()), "step {n}");
        }
        if finished {
            break;
        }
    }
}

/// A listed table holding an entry newer than the manifest's last sequence
/// isn't the table the manifest means.
#[test]
fn listed_table_newer_than_manifest_is_corruption() {
    let fs = SimFs::new();
    // /db: k=v at seqno 1, flushed. The manifest's last sequence is 1.
    let db = open(&fs).unwrap();
    db.put(b"k", b"v").unwrap();
    db.flush().unwrap();
    close(db);
    // /other: the same k=v, but at seqno 2, in its own table.
    let other = Db::open_with_fs("/other", Options::default(), Arc::new(fs.clone())).unwrap();
    other.put(b"k", b"v").unwrap();
    other.flush().unwrap();
    other.put(b"k", b"v").unwrap();
    other.flush().unwrap();
    other.close().unwrap();
    let newest = fs
        .list(Path::new("/other"))
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".sst"))
        .max()
        .unwrap();
    let src = Path::new("/other").join(newest);
    let ours = path(&with_suffix(&fs, ".sst")[0]);
    assert_eq!(
        fs.file_len(&src),
        fs.file_len(&ours),
        "same size, so only max_seqno differs"
    );
    fs.copy_file(&src, &ours);
    let msg = corruption_message(open(&fs));
    assert!(msg.contains("last sequence"), "{msg}");
}

/// Small memtable, compaction on with tiny levels, and a 512-byte manifest
/// limit: a handful of flushes and compactions fill it.
fn rotating() -> Options {
    Options {
        memtable_size: 1024,
        max_manifest_size: 512,
        compaction: strata::CompactionOptions {
            l0_trigger: 2,
            level1_size: 4096,
            level_multiplier: 2,
            table_target_size: 1024,
            ..Default::default()
        },
        ..Options::default()
    }
}

fn open_rotating(fs: &SimFs) -> strata::Result<Db> {
    Db::open_with_fs(DIR, rotating(), Arc::new(fs.clone()))
}

fn put_round(db: &Db, round: u32) {
    for i in 0..40u32 {
        db.put(
            format!("key{i:03}").as_bytes(),
            format!("r{round}").as_bytes(),
        )
        .unwrap();
    }
}

#[test]
fn manifest_rotates_by_size() {
    let fs = SimFs::new();
    let db = open_rotating(&fs).unwrap();
    let mut seen = BTreeSet::new();
    for round in 0..60 {
        put_round(&db, round);
        db.flush().unwrap();
        let manifests = with_suffix(&fs, "")
            .into_iter()
            .filter(|n| n.starts_with("MANIFEST-"))
            .collect::<Vec<_>>();
        assert_eq!(manifests, vec![current_manifest(&fs)], "round {round}");
        seen.insert(current_manifest(&fs));
    }
    assert!(seen.len() > 2, "rotated only {} times", seen.len() - 1);
    let expected = all(&db);
    let levels = db.stats().levels;
    close(db);
    let db = open_rotating(&fs).unwrap();
    assert_eq!(all(&db), expected);
    assert_eq!(db.stats().levels, levels);
}

#[test]
fn rotated_manifest_is_one_snapshot() {
    let fs = SimFs::new();
    // No compaction: the rotating flush is then the last edit, and the
    // new manifest holds only its snapshot.
    let mut o = rotating();
    o.compaction.auto = false;
    let db = Db::open_with_fs(DIR, o, Arc::new(fs.clone())).unwrap();
    let first = current_manifest(&fs);
    let mut round = 0;
    while current_manifest(&fs) == first {
        put_round(&db, round);
        db.flush().unwrap();
        round += 1;
        assert!(round < 100, "never rotated");
    }
    let edits = read_manifest(&fs, &path(&current_manifest(&fs))).unwrap();
    assert_eq!(edits.len(), 1, "a fresh manifest holds one snapshot edit");
    let e = &edits[0];
    assert!(e.log_number.is_some() && e.next_file_number.is_some() && e.last_sequence.is_some());
    assert!(e.deleted_files.is_empty());
    let tables: usize = db.stats().levels.iter().map(|l| l.tables).sum();
    assert_eq!(e.new_files.len(), tables);
    assert!(
        number(&current_manifest(&fs)) < e.next_file_number,
        "the snapshot's counter is past the manifest's own number"
    );
}

/// Flushes until the next one rotates the manifest; returns how many.
fn flushes_before_rotation() -> u32 {
    let fs = SimFs::new();
    let db = open_rotating(&fs).unwrap();
    let first = current_manifest(&fs);
    for round in 0..100 {
        put_round(&db, round);
        db.flush().unwrap();
        if current_manifest(&fs) != first {
            return round;
        }
    }
    panic!("the manifest never rotated")
}

#[test]
fn crash_at_every_step_of_a_rotation() {
    let k = flushes_before_rotation();
    for n in 0.. {
        assert!(n < 10_000, "rotation never finished");
        let crashes: [&dyn Fn(&SimFs); 3] = [
            &|fs| fs.crash(),
            &|fs| fs.crash_reordered(n as u64),
            &|fs| fs.crash_reordered(n as u64 + 1000),
        ];
        let mut finished = false;
        for crash in crashes {
            let fs = SimFs::new();
            let db = open_rotating(&fs).unwrap();
            for round in 0..k {
                put_round(&db, round);
                db.flush().unwrap();
            }
            let before = current_manifest(&fs);
            put_round(&db, k);
            let expected = all(&db);
            fs.kill_after(n);
            finished = db.flush().is_ok();
            if finished {
                assert_ne!(current_manifest(&fs), before, "this flush rotates");
            }
            crash(&fs);
            drop(db);
            let db =
                open_rotating(&fs).unwrap_or_else(|e| panic!("step {n}: reopen failed: {e:?}"));
            assert_eq!(all(&db), expected, "after dying at step {n} of a rotation");
        }
        if finished {
            break;
        }
    }
}
