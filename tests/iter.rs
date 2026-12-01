//! The streaming iterator (milestone 6): `Db::iter`, and `scan` built on it.

use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::path::Path;
use std::sync::Arc;

use strata::fs::{FileSystem, SimFs};
use strata::{Db, DbIter, Error, Options};

const DIR: &str = "/db";

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

fn open(fs: &SimFs, o: Options) -> Db {
    Db::open_with_fs(DIR, o, Arc::new(fs.clone())).unwrap()
}

fn rows(pairs: &[(&str, &str)]) -> Rows {
    pairs
        .iter()
        .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect()
}

fn drain(it: DbIter) -> Rows {
    it.collect::<strata::Result<Rows>>().unwrap()
}

#[test]
fn iter_matches_scan_semantics() {
    let fs = SimFs::new();
    let db = open(&fs, Options::default());
    for k in ["a", "b", "c", "d", "e"] {
        db.put(k.as_bytes(), b"old").unwrap();
    }
    db.flush().unwrap();
    db.put(b"b", b"new").unwrap(); // newest value wins
    db.delete(b"c").unwrap(); // tombstone hides the table's value
    db.put(b"f", b"f").unwrap();

    let check = |s: Bound<&[u8]>, e: Bound<&[u8]>, want: &[(&str, &str)]| {
        let got = drain(db.iter(s, e).unwrap());
        assert_eq!(got, rows(want), "{s:?}..{e:?}");
        assert_eq!(db.scan(s, e).unwrap(), got, "scan agrees");
    };
    let all = [
        ("a", "old"),
        ("b", "new"),
        ("d", "old"),
        ("e", "old"),
        ("f", "f"),
    ];
    check(Unbounded, Unbounded, &all);
    check(
        Included(b"b"),
        Included(b"d"),
        &[("b", "new"), ("d", "old")],
    );
    check(Excluded(b"b"), Excluded(b"e"), &[("d", "old")]);
    check(Excluded(b"a"), Unbounded, &all[1..]);
    check(Unbounded, Excluded(b"b"), &[("a", "old")]);
    check(Included(b"c"), Included(b"c"), &[]); // deleted
    check(Included(b"bb"), Excluded(b"d"), &[]); // between keys
    check(Included(b"d"), Included(b"b"), &[]); // reversed
    check(Included(b"d"), Excluded(b"d"), &[]); // empty
    check(Excluded(b"d"), Included(b"d"), &[]);
}

#[test]
fn snapshot_is_fixed_at_creation() {
    let fs = SimFs::new();
    let db = open(&fs, Options::default());
    db.put(b"a", b"1").unwrap();
    db.put(b"b", b"1").unwrap();
    db.put(b"c", b"1").unwrap();
    let it = db.iter(Unbounded, Unbounded).unwrap();

    db.put(b"a", b"2").unwrap(); // a newer, invisible version of a
    db.delete(b"b").unwrap();
    db.put(b"bb", b"1").unwrap();
    db.flush().unwrap();
    db.put(b"d", b"1").unwrap();

    assert_eq!(drain(it), rows(&[("a", "1"), ("b", "1"), ("c", "1")]));
    let now = drain(db.iter(Unbounded, Unbounded).unwrap());
    assert_eq!(
        now,
        rows(&[("a", "2"), ("bb", "1"), ("c", "1"), ("d", "1")])
    );
}

#[test]
fn iterator_survives_many_flushes() {
    let fs = SimFs::new();
    let db = open(
        &fs,
        Options {
            memtable_size: 64 * 1024,
            // Counts tables as flushes; compaction would merge them.
            // `iterator_survives_compaction` covers compactions.
            compaction: strata::CompactionOptions {
                auto: false,
                ..Default::default()
            },
            ..Options::default()
        },
    );
    let key = |i: u32| format!("key{i:05}").into_bytes();
    for i in 0..1000 {
        db.put(&key(i), b"original").unwrap();
    }
    let mut it = db.iter(Unbounded, Unbounded).unwrap();
    let mut got = Vec::new();
    let mut i = 0u32;
    loop {
        // 20 writes between rows: overwrites, deletes and new keys.
        for _ in 0..20 {
            match i % 3 {
                0 => db.put(&key(i % 1000), b"overwritten").unwrap(),
                1 => db.delete(&key(i % 1000)).unwrap(),
                _ => db.put(&key(1000 + i), b"new").unwrap(),
            }
            i += 1;
        }
        match it.next() {
            Some(row) => got.push(row.unwrap()),
            None => break,
        }
    }
    assert!(i >= 20_000, "{i} writes happened during the scan");
    let tables = fs
        .list(Path::new(DIR))
        .unwrap()
        .iter()
        .filter(|n| n.ends_with(".sst"))
        .count();
    assert!(tables > 3, "{tables} flushes happened during the scan");
    let want: Rows = (0..1000).map(|i| (key(i), b"original".to_vec())).collect();
    assert_eq!(got, want);
}

#[test]
fn iter_after_close_errors_once() {
    let fs = SimFs::new();
    let db = open(&fs, Options::default());
    db.put(b"a", b"1").unwrap();
    db.put(b"b", b"2").unwrap();
    let mut it = db.iter(Unbounded, Unbounded).unwrap();
    assert_eq!(it.next().unwrap().unwrap(), (b"a".to_vec(), b"1".to_vec()));
    db.close().unwrap();
    assert!(matches!(it.next(), Some(Err(Error::Closed))));
    assert!(it.next().is_none());
    assert!(it.next().is_none());
    assert!(matches!(db.iter(Unbounded, Unbounded), Err(Error::Closed)));
}

#[test]
fn fault_mid_scan() {
    let fs = SimFs::new();
    let db = open(&fs, Options::default());
    for i in 0..5000u32 {
        db.put(format!("key{i:05}").as_bytes(), &[b'v'; 16])
            .unwrap();
    }
    db.flush().unwrap();
    db.close().unwrap();
    drop(db);
    let db = open(&fs, Options::default());
    let name = fs
        .list(Path::new(DIR))
        .unwrap()
        .into_iter()
        .filter(|n| n.ends_with(".sst"))
        .collect::<Vec<_>>();
    assert_eq!(name.len(), 1, "one table: {name:?}");
    let path = Path::new(DIR).join(&name[0]);
    // A third of the way in is well inside the data blocks (the filter,
    // index and footer are a small tail).
    fs.corrupt_byte(&path, fs.file_len(&path).unwrap() / 3);

    let mut it = db.iter(Unbounded, Unbounded).unwrap();
    let mut good = 0;
    let err = loop {
        match it.next() {
            Some(Ok(_)) => good += 1,
            Some(Err(e)) => break e,
            None => panic!("the scan ended without reporting the damage"),
        }
    };
    assert!(matches!(err, Error::Corruption(_)), "{err:?}");
    assert!(good > 0 && good < 5000, "{good} rows before the damage");
    assert!(it.next().is_none(), "nothing after the error");
    assert!(it.next().is_none());
    assert!(matches!(
        db.scan(Unbounded, Unbounded),
        Err(Error::Corruption(_))
    ));

    // Damage in the very first block is found while positioning, so
    // creating the iterator fails.
    fs.corrupt_byte(&path, 10);
    assert!(matches!(
        db.iter(Unbounded, Unbounded),
        Err(Error::Corruption(_))
    ));
}

#[test]
fn streaming_counters() {
    let fs = SimFs::new();
    let db = open(&fs, Options::default());
    for round in 0..3u32 {
        for k in ["a", "b", "c"] {
            db.put(k.as_bytes(), &round.to_le_bytes()).unwrap();
        }
        db.flush().unwrap();
    }
    db.put(b"a", b"latest").unwrap();
    let mut it = db.iter(Unbounded, Unbounded).unwrap();
    assert_eq!(it.sources(), 1 + 3, "the memtable and three L0 tables");
    let n = (&mut it).count();
    assert_eq!(n, 3);
    // 3 versions of each key in tables, plus a's newest in the memtable.
    assert_eq!(it.entries_examined(), 10);

    let fresh = drain(db.iter(Included(b"b"), Included(b"b")).unwrap());
    assert_eq!(fresh.len(), 1);
}

#[test]
fn db_iter_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<DbIter>();

    let db = Db::open_in_memory(Options::default()).unwrap();
    db.put(b"k", b"v").unwrap();
    let it = db.iter(Unbounded, Unbounded).unwrap();
    let got = std::thread::spawn(move || drain(it)).join().unwrap();
    assert_eq!(got, rows(&[("k", "v")]));
}
