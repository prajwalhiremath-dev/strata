//! [`DbIter`]: the public, streaming range iterator.

use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{InternalIterator, MemIter, MergingIter};
use crate::db::ReadState;
use crate::key::{InternalKey, MAX_SEQNO, SeqNo, ValueKind, parse_encoded};
use crate::{Error, Result};

/// Live key/value pairs in key order, read lazily, as of the moment the
/// iterator was created. Returned by [`Db::iter`](crate::Db::iter).
///
/// It merges every source (the memtable, the memtable being flushed and
/// every table) into one sorted stream of versions, then for each key
/// keeps the newest version its snapshot can see, and hides deletions.
/// Writes, flushes and deletions after creation don't change what it
/// returns: it holds the read state it started from, which keeps those
/// tables from being deleted (chapter 06).
///
/// Creating it already positions every source on the start key, so
/// [`Db::iter`](crate::Db::iter) itself can fail (for example with
/// `Corruption` if that first block is damaged). After that, an error is
/// yielded once by `next`; after it, the iterator returns `None`.
pub struct DbIter {
    inner: MergingIter,
    /// Holds the version (and so its tables) for the iterator's life.
    _state: Arc<ReadState>,
    snapshot: SeqNo,
    end: Bound<Vec<u8>>,
    /// The user key already decided (a row was emitted or it was deleted,
    /// or it is an excluded start). Its remaining, older versions are
    /// skipped.
    decided: Option<Vec<u8>>,
    /// The cursor still sits on the entry of the row last returned.
    advance_first: bool,
    closed: Arc<AtomicBool>,
    done: bool,
}

impl DbIter {
    /// An iterator over `state` at `snapshot`. `closed` is the database's
    /// closed flag.
    pub(crate) fn new(
        state: Arc<ReadState>,
        snapshot: SeqNo,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
        closed: Arc<AtomicBool>,
    ) -> Result<DbIter> {
        let mut children: Vec<Box<dyn InternalIterator>> =
            vec![Box::new(MemIter::new(state.mem.clone()))];
        if let Some(imm) = &state.imm {
            children.push(Box::new(MemIter::new(imm.clone())));
        }
        children.extend(state.version.iterators());
        let mut inner = MergingIter::new(children);
        // (k, MAX_SEQNO, Put) is the smallest internal key for k, and
        // (k, 0, Delete) the largest.
        let mut decided = None;
        match start {
            Bound::Included(k) => {
                inner.seek(&InternalKey::new(k, MAX_SEQNO, ValueKind::Put).encode())?
            }
            Bound::Excluded(k) => {
                inner.seek(&InternalKey::new(k, 0, ValueKind::Delete).encode())?;
                decided = Some(k.to_vec());
            }
            Bound::Unbounded => inner.seek_to_first()?,
        }
        Ok(DbIter {
            inner,
            _state: state,
            snapshot,
            end: end.map(<[u8]>::to_vec),
            decided,
            advance_first: false,
            closed,
            done: false,
        })
    }

    /// Internal entries (versions and tombstones of every source) the
    /// merge has produced so far. Divided by the rows returned, it's the
    /// scan's read amplification (chapter 06).
    pub fn entries_examined(&self) -> u64 {
        self.inner.entries_examined()
    }

    /// How many sources are merged: the memtables plus one per L0 table
    /// plus one per non-empty deeper level.
    pub fn sources(&self) -> usize {
        self.inner.len()
    }

    fn past_end(&self, user_key: &[u8]) -> bool {
        match &self.end {
            Bound::Included(e) => user_key > e.as_slice(),
            Bound::Excluded(e) => user_key >= e.as_slice(),
            Bound::Unbounded => false,
        }
    }

    fn step(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if std::mem::take(&mut self.advance_first) {
            self.inner.next()?;
        }
        while self.inner.valid() {
            let (user, seqno, kind) = parse_encoded(self.inner.key())?;
            if self.past_end(user) {
                return Ok(None);
            }
            let older = self.decided.as_deref() == Some(user);
            if !older && seqno <= self.snapshot {
                // The newest version this snapshot can see decides the key.
                let decided = self.decided.get_or_insert_with(Vec::new);
                decided.clear();
                decided.extend_from_slice(user);
                if kind == ValueKind::Put {
                    self.advance_first = true;
                    return Ok(Some((decided.clone(), self.inner.value().to_vec())));
                }
            }
            self.inner.next()?;
        }
        Ok(None)
    }
}

impl Iterator for DbIter {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if self.closed.load(Ordering::Acquire) {
            self.done = true;
            return Some(Err(Error::Closed));
        }
        match self.step() {
            Ok(Some(row)) => Some(Ok(row)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

impl std::fmt::Debug for DbIter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbIter")
            .field("snapshot", &self.snapshot)
            .field("sources", &self.sources())
            .field("entries_examined", &self.entries_examined())
            .field("done", &self.done)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::SimFs;
    use crate::memtable::{Lookup, Memtable};
    use crate::version::set::testutil::{build_table, version_of};
    use crate::version::set::{TableFile, Version};
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    type History = Vec<(Vec<u8>, Option<Vec<u8>>)>;

    /// Every version in `ops[range]`, seqno = index + 1, sorted.
    fn entries(ops: &History, range: std::ops::Range<usize>) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut out: Vec<(InternalKey, Vec<u8>)> = range
            .map(|i| {
                let (k, v) = &ops[i];
                let seq = i as u64 + 1;
                match v {
                    Some(v) => (InternalKey::new(k, seq, ValueKind::Put), v.clone()),
                    None => (InternalKey::new(k, seq, ValueKind::Delete), vec![]),
                }
            })
            .collect();
        out.sort();
        out.into_iter().map(|(k, v)| (k.encode(), v)).collect()
    }

    /// Cut a sorted run into non-empty tables at the given positions.
    fn cut(
        fs: &SimFs,
        number: &mut u64,
        run: Vec<(Vec<u8>, Vec<u8>)>,
        at: &[usize],
    ) -> Vec<Arc<TableFile>> {
        let mut points: Vec<usize> = at.iter().map(|&p| p % (run.len() + 1)).collect();
        points.extend([0, run.len()]);
        points.sort_unstable();
        points.dedup();
        points
            .windows(2)
            .map(|w| {
                *number += 1;
                build_table(fs, *number, &run[w[0]..w[1]])
            })
            .collect()
    }

    fn memtable(ops: &History, range: std::ops::Range<usize>) -> Arc<Memtable> {
        let m = Memtable::new();
        for i in range {
            let (k, v) = &ops[i];
            match v {
                Some(v) => m.insert(i as u64 + 1, ValueKind::Put, k, v),
                None => m.insert(i as u64 + 1, ValueKind::Delete, k, b""),
            }
        }
        Arc::new(m)
    }

    /// `Db::get`'s order: memtables, then the version.
    fn get(state: &ReadState, key: &[u8], snapshot: SeqNo) -> Option<Vec<u8>> {
        for mem in std::iter::once(&state.mem).chain(&state.imm) {
            match mem.get(key, snapshot) {
                Lookup::Found(v) => return Some(v),
                Lookup::Deleted => return None,
                Lookup::NotFound => {}
            }
        }
        match state.version.get(key, snapshot).unwrap() {
            Lookup::Found(v) => Some(v),
            _ => None,
        }
    }

    /// A table whose checksums are valid but which holds a key too short to
    /// be an internal key: every read path reports corruption, none panics.
    #[test]
    fn short_key_in_a_table_is_corruption() {
        use crate::fs::FileSystem;
        use crate::sstable::Table;
        use crate::sstable::block::BlockBuilder;
        use crate::sstable::format::{BLOCK_TRAILER_LEN, BlockHandle, Footer, append_trailer};
        use crate::version::FileMeta;
        use std::path::Path;

        // The builder refuses such a key, so write the bytes by hand: one
        // data block and an index block, each holding the key "abc".
        let block = |key: &[u8], value: &[u8]| {
            let mut b = BlockBuilder::new(1);
            b.add(key, value);
            let mut out = b.finish();
            append_trailer(&mut out);
            out
        };
        let mut file = block(b"abc", b"v");
        let data = BlockHandle {
            offset: 0,
            size: (file.len() - BLOCK_TRAILER_LEN) as u64,
        };
        let mut handle = Vec::new();
        data.encode_to(&mut handle);
        let index_at = file.len() as u64;
        let index = block(b"abc", &handle);
        let index_size = (index.len() - BLOCK_TRAILER_LEN) as u64;
        file.extend_from_slice(&index);
        let footer = Footer {
            index: BlockHandle {
                offset: index_at,
                size: index_size,
            },
            filter: BlockHandle { offset: 0, size: 0 },
            max_seqno: 0,
        };
        file.extend_from_slice(&footer.encode());
        let fs = SimFs::new();
        fs.create_dir_all(Path::new("/t")).unwrap();
        let path = Path::new("/t/bad.sst");
        fs.create(path).unwrap().append(&file).unwrap();
        let bad = Arc::new(TableFile {
            meta: FileMeta {
                number: 1,
                file_size: file.len() as u64,
                smallest: InternalKey::new(b"a", 1, ValueKind::Put).encode(),
                largest: InternalKey::new(b"b", 1, ValueKind::Put).encode(),
            },
            table: Arc::new(Table::open(fs.open_random(path).unwrap()).unwrap()),
        });
        let mem = Memtable::new();
        mem.insert(5, ValueKind::Put, b"zz", b"1"); // a second source to merge
        let state = Arc::new(ReadState {
            mem: Arc::new(mem),
            imm: None,
            version: Arc::new(version_of(vec![vec![bad]])),
        });
        let corrupt = |r: Result<()>| matches!(r, Err(Error::Corruption(_)));
        let scan = |s: Bound<&[u8]>| -> Result<()> {
            DbIter::new(
                state.clone(),
                9,
                s,
                Bound::Unbounded,
                Arc::new(AtomicBool::new(false)),
            )?
            .collect::<Result<Vec<_>>>()
            .map(|_| ())
        };
        assert!(corrupt(scan(Bound::Unbounded)), "unbounded scan");
        assert!(corrupt(scan(Bound::Included(b"a"))), "seek");
        assert!(corrupt(state.version.get(b"a", 9).map(|_| ())), "get");
    }

    fn arb_key() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(b'a'..=b'e', 1..=3)
    }

    fn arb_bound() -> impl Strategy<Value = Bound<Vec<u8>>> {
        prop_oneof![
            arb_key().prop_map(Bound::Included),
            arb_key().prop_map(Bound::Excluded),
            Just(Bound::Unbounded),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn multi_level_model(
            ops in proptest::collection::vec(
                (arb_key(), proptest::option::of(proptest::collection::vec(any::<u8>(), 0..4))),
                0..200,
            ),
            mut ages in proptest::collection::vec(0usize..=200, 4),
            l0_tables in 1usize..=3,
            l1_cuts in proptest::collection::vec(0usize..=200, 0..5),
            l2_cuts in proptest::collection::vec(0usize..=200, 0..5),
            snapshots in proptest::collection::vec(0u64..=201, 1..6),
            bounds in proptest::collection::vec((arb_bound(), arb_bound()), 0..6),
        ) {
            // Oldest to newest: L2 | L1 | L0 | imm | mem.
            let n = ops.len();
            for a in &mut ages {
                *a = (*a).min(n);
            }
            ages.sort_unstable();
            let [c1, c2, c3, c4] = [ages[0], ages[1], ages[2], ages[3]];
            let fs = SimFs::new();
            let mut number = 0;
            let l2 = cut(&fs, &mut number, entries(&ops, 0..c1), &l2_cuts);
            let l1 = cut(&fs, &mut number, entries(&ops, c1..c2), &l1_cuts);
            // L0: consecutive seqno ranges, newer ranges in higher numbers.
            let mut l0 = Vec::new();
            let per = (c3 - c2).div_ceil(l0_tables).max(1);
            let mut s = c2;
            while s < c3 {
                let e = (s + per).min(c3);
                number += 1;
                l0.push(build_table(&fs, number, &entries(&ops, s..e)));
                s = e;
            }
            let version: Version = version_of(vec![l0, l1, l2]);
            let imm = (c4 > c3).then(|| memtable(&ops, c3..c4));
            let state = Arc::new(ReadState {
                mem: memtable(&ops, c4..n),
                imm,
                version: Arc::new(version),
            });

            for snap in snapshots {
                let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
                for (k, v) in ops.iter().take(snap as usize) {
                    match v {
                        Some(v) => { model.insert(k.clone(), v.clone()); }
                        None => { model.remove(k); }
                    }
                }
                for (k, _) in &ops {
                    prop_assert_eq!(get(&state, k, snap), model.get(k).cloned(), "get {:?} @{}", k, snap);
                }
                prop_assert_eq!(get(&state, b"zz", snap), None);

                let open = |s: Bound<&[u8]>, e: Bound<&[u8]>| {
                    DbIter::new(state.clone(), snap, s, e, Arc::new(AtomicBool::new(false)))
                        .unwrap()
                        .collect::<Result<Vec<_>>>()
                        .unwrap()
                };
                let all: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                prop_assert_eq!(open(Bound::Unbounded, Bound::Unbounded), all, "all @{}", snap);
                for (a, b) in &bounds {
                    let (a, b) = (a.as_ref().map(Vec::as_slice), b.as_ref().map(Vec::as_slice));
                    let after_start = |k: &[u8]| match a {
                        Bound::Included(s) => k >= s,
                        Bound::Excluded(s) => k > s,
                        Bound::Unbounded => true,
                    };
                    let before_end = |k: &[u8]| match b {
                        Bound::Included(e) => k <= e,
                        Bound::Excluded(e) => k < e,
                        Bound::Unbounded => true,
                    };
                    let want: Vec<_> = model
                        .iter()
                        .filter(|(k, _)| after_start(k) && before_end(k))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    prop_assert_eq!(open(a, b), want, "{:?}..{:?} @{}", a, b, snap);
                }
            }
        }
    }
}
