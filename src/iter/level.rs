//! [`LevelIter`]: a cursor over one level ≥ 1, one table at a time.

use std::sync::Arc;

use super::InternalIterator;
use crate::Result;
use crate::key::compare_encoded;
use crate::sstable::{Table, TableIter};
use crate::version::set::TableFile;

/// Walks a level whose tables are sorted and don't overlap (levels 1 and
/// deeper), so the level reads as one sorted run. At most one table cursor
/// is open at a time: a seek binary-searches for the one table that can
/// hold the target, and only that table's blocks are read.
pub(crate) struct LevelIter {
    files: Vec<Arc<TableFile>>,
    index: usize,
    current: Option<TableIter<Arc<Table>>>,
}

impl LevelIter {
    /// `files` sorted by `smallest`, non-overlapping. Not valid until
    /// positioned.
    pub(crate) fn new(files: Vec<Arc<TableFile>>) -> LevelIter {
        LevelIter {
            files,
            index: 0,
            current: None,
        }
    }

    fn open(&mut self, index: usize) {
        self.index = index;
        self.current = self.files.get(index).map(|f| f.table.iter_arc());
    }

    /// While the open table is used up, move to the next table's first
    /// entry.
    fn skip_exhausted_tables(&mut self) -> Result<()> {
        while self.current.as_ref().is_some_and(|c| !c.valid()) {
            self.open(self.index + 1);
            if let Some(c) = self.current.as_mut() {
                c.seek_to_first()?;
            }
        }
        Ok(())
    }
}

impl InternalIterator for LevelIter {
    fn valid(&self) -> bool {
        self.current.as_ref().is_some_and(|c| c.valid())
    }

    fn key(&self) -> &[u8] {
        self.current.as_ref().expect("iterator is not valid").key()
    }

    fn value(&self) -> &[u8] {
        self.current
            .as_ref()
            .expect("iterator is not valid")
            .value()
    }

    fn seek_to_first(&mut self) -> Result<()> {
        self.open(0);
        if let Some(c) = self.current.as_mut() {
            c.seek_to_first()?;
        }
        self.skip_exhausted_tables()
    }

    fn seek(&mut self, target: &[u8]) -> Result<()> {
        // The first table whose largest key is >= target holds the first
        // entry >= target (tables are disjoint and sorted).
        let i = self
            .files
            .partition_point(|f| compare_encoded(&f.meta.largest, target).is_lt());
        self.open(i);
        if let Some(c) = self.current.as_mut() {
            c.seek(target)?;
        }
        self.skip_exhausted_tables()
    }

    fn next(&mut self) -> Result<()> {
        if !self.valid() {
            return Ok(());
        }
        self.current.as_mut().expect("valid").next()?;
        self.skip_exhausted_tables()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::SimFs;
    use crate::key::{InternalKey, ValueKind};
    use crate::version::set::testutil::build_table;

    fn ik(user: &[u8], seq: u64) -> Vec<u8> {
        InternalKey::new(user, seq, ValueKind::Put).encode()
    }

    /// Five tables: table i holds "t{i}a" and "t{i}c" (seqno 1).
    fn five(fs: &SimFs) -> Vec<Arc<TableFile>> {
        (0..5u64)
            .map(|i| {
                let a = ik(format!("t{i}a").as_bytes(), 1);
                let c = ik(format!("t{i}c").as_bytes(), 1);
                build_table(fs, i + 1, &[(a, vec![]), (c, vec![])])
            })
            .collect()
    }

    fn walk(it: &mut LevelIter) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while it.valid() {
            out.push(it.key().to_vec());
            it.next().unwrap();
        }
        out
    }

    #[test]
    fn level_iter_walks_all_files() {
        let fs = SimFs::new();
        let mut it = LevelIter::new(five(&fs));
        assert!(!it.valid());
        it.seek_to_first().unwrap();
        let expected: Vec<_> = (0..5)
            .flat_map(|i| {
                [
                    ik(format!("t{i}a").as_bytes(), 1),
                    ik(format!("t{i}c").as_bytes(), 1),
                ]
            })
            .collect();
        assert_eq!(walk(&mut it), expected);
        it.next().unwrap();
        assert!(!it.valid());
    }

    #[test]
    fn level_iter_empty() {
        let mut it = LevelIter::new(vec![]);
        it.seek_to_first().unwrap();
        assert!(!it.valid());
        it.seek(&ik(b"a", 1)).unwrap();
        assert!(!it.valid());
    }

    #[test]
    fn level_iter_seek() {
        let fs = SimFs::new();
        let mut it = LevelIter::new(five(&fs));
        let mut seek = |t: Vec<u8>| {
            it.seek(&t).unwrap();
            it.valid().then(|| it.key().to_vec())
        };
        assert_eq!(
            seek(ik(b"a", 1)),
            Some(ik(b"t0a", 1)),
            "before the first table"
        );
        assert_eq!(seek(ik(b"t2b", 1)), Some(ik(b"t2c", 1)), "inside a table");
        assert_eq!(
            seek(ik(b"t2d", 1)),
            Some(ik(b"t3a", 1)),
            "between two tables"
        );
        assert_eq!(seek(ik(b"t4c", 1)), Some(ik(b"t4c", 1)), "the last entry");
        assert_eq!(seek(ik(b"z", 1)), None, "after the last table");

        // A straddling key: A = [a@3, k@9, k@7], B = [k@5, k@2, z@1].
        let a = build_table(
            &fs,
            10,
            &[
                (ik(b"a", 3), vec![]),
                (ik(b"k", 9), vec![]),
                (ik(b"k", 7), vec![]),
            ],
        );
        let b = build_table(
            &fs,
            11,
            &[
                (ik(b"k", 5), vec![]),
                (ik(b"k", 2), vec![]),
                (ik(b"z", 1), vec![]),
            ],
        );
        let mut it = LevelIter::new(vec![a.clone(), b]);
        it.seek(&ik(b"k", 6)).unwrap();
        assert_eq!(
            a.table.data_block_reads(),
            0,
            "k@6 sorts after all of A: no block of A is read"
        );
        assert_eq!(walk(&mut it), vec![ik(b"k", 5), ik(b"k", 2), ik(b"z", 1)]);
        it.seek(&ik(b"k", 8)).unwrap();
        assert_eq!(
            walk(&mut it),
            vec![ik(b"k", 7), ik(b"k", 5), ik(b"k", 2), ik(b"z", 1)],
            "crosses from A into B"
        );
    }

    #[test]
    fn level_iter_opens_one_table_at_a_time() {
        let fs = SimFs::new();
        let files = five(&fs);
        let mut it = LevelIter::new(files.clone());
        it.seek(&ik(b"t3a", 1)).unwrap();
        assert_eq!(it.key(), ik(b"t3a", 1));
        let reads: Vec<u64> = files.iter().map(|f| f.table.data_block_reads()).collect();
        assert_eq!(reads, vec![0, 0, 0, 1, 0]);
    }
}
