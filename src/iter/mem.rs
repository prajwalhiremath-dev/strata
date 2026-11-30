//! [`MemIter`]: a cursor over a memtable that never blocks writers for long.

use std::ops::Bound;
use std::sync::Arc;

use super::InternalIterator;
use crate::Result;
use crate::key::InternalKey;
use crate::memtable::Memtable;

/// A memtable cursor.
///
/// It keeps a copy of the current entry. Each move takes the memtable's
/// read lock just long enough to find the next entry after that copy, then
/// lets go, so a long scan never holds the lock between rows and writers
/// keep going. The cost is a lookup and a copy per step (chapter 06).
///
/// Entries inserted while it iterates may or may not appear, depending on
/// where they sort relative to the cursor; `DbIter`'s snapshot hides them
/// either way, because they're newer than the snapshot.
pub(crate) struct MemIter {
    mem: Arc<Memtable>,
    current: Option<Current>,
}

struct Current {
    key: InternalKey,
    encoded: Vec<u8>,
    value: Vec<u8>,
}

impl MemIter {
    /// A cursor over `mem`. Not valid until positioned.
    pub(crate) fn new(mem: Arc<Memtable>) -> MemIter {
        MemIter { mem, current: None }
    }

    fn land(&mut self, bound: Bound<&InternalKey>) {
        self.current = self
            .mem
            .first_at_or_after(bound)
            .map(|(key, value)| Current {
                encoded: key.encode(),
                key,
                value,
            });
    }
}

impl InternalIterator for MemIter {
    fn valid(&self) -> bool {
        self.current.is_some()
    }

    fn key(&self) -> &[u8] {
        &self
            .current
            .as_ref()
            .expect("iterator is not valid")
            .encoded
    }

    fn value(&self) -> &[u8] {
        &self.current.as_ref().expect("iterator is not valid").value
    }

    fn seek_to_first(&mut self) -> Result<()> {
        self.land(Bound::Unbounded);
        Ok(())
    }

    fn seek(&mut self, target: &[u8]) -> Result<()> {
        let target = InternalKey::decode(target)?;
        self.land(Bound::Included(&target));
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        if let Some(cur) = self.current.take() {
            self.land(Bound::Excluded(&cur.key));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::ValueKind::{self, Delete, Put};
    use proptest::prelude::*;

    fn ik(user: &[u8], seq: u64) -> Vec<u8> {
        InternalKey::new(user, seq, Put).encode()
    }

    fn walk(it: &mut MemIter) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut out = Vec::new();
        while it.valid() {
            out.push((it.key().to_vec(), it.value().to_vec()));
            it.next().unwrap();
        }
        out
    }

    proptest! {
        #[test]
        fn mem_iter_matches_entries(
            ops in proptest::collection::vec(
                (proptest::collection::vec(0u8..4, 1..3), any::<bool>(), any::<u8>()),
                0..60,
            )
        ) {
            let m = Arc::new(Memtable::new());
            for (i, (k, put, v)) in ops.iter().enumerate() {
                let kind = if *put { Put } else { Delete };
                m.insert(i as u64 + 1, kind, k, &[*v]);
            }
            let expected: Vec<_> = m.entries().into_iter().map(|(k, v)| (k.encode(), v)).collect();
            let mut it = MemIter::new(m);
            it.seek_to_first().unwrap();
            prop_assert_eq!(walk(&mut it), expected);
        }
    }

    #[test]
    fn mem_iter_seek() {
        let m = Arc::new(Memtable::new());
        m.insert(9, Put, b"k", b"9");
        m.insert(5, Put, b"k", b"5");
        m.insert(1, Put, b"k", b"1");
        m.insert(3, Put, b"m", b"m");
        let mut it = MemIter::new(m);
        let mut seek = |t: Vec<u8>| {
            it.seek(&t).unwrap();
            it.valid().then(|| it.key().to_vec())
        };
        assert_eq!(seek(ik(b"a", 1)), Some(ik(b"k", 9)), "before every key");
        assert_eq!(seek(ik(b"k", 9)), Some(ik(b"k", 9)), "exact hit");
        assert_eq!(seek(ik(b"k", 6)), Some(ik(b"k", 5)), "between versions");
        assert_eq!(seek(ik(b"k", 0)), Some(ik(b"m", 3)), "past k's versions");
        assert_eq!(seek(ik(b"l", 7)), Some(ik(b"m", 3)), "between user keys");
        assert_eq!(seek(ik(b"z", 1)), None, "after every key");
    }

    #[test]
    fn inserts_during_iteration_do_not_break_it() {
        let m = Arc::new(Memtable::new());
        for (s, k) in [(1, b"a"), (2, b"c"), (3, b"e")] {
            m.insert(s, Put, k, k);
        }
        let mut it = MemIter::new(m.clone());
        it.seek_to_first().unwrap();
        it.next().unwrap();
        assert_eq!(it.key(), ik(b"c", 2));
        m.insert(4, Put, b"b", b"b"); // sorts before the cursor: never seen
        m.insert(5, Put, b"d", b"d");
        it.next().unwrap();
        assert_eq!(it.key(), ik(b"d", 5));
        it.next().unwrap();
        assert_eq!(it.key(), ik(b"e", 3));
        it.next().unwrap();
        assert!(!it.valid());
        it.next().unwrap(); // a no-op once exhausted
        assert!(!it.valid());
    }

    #[test]
    fn empty() {
        let mut it = MemIter::new(Arc::new(Memtable::new()));
        assert!(!it.valid(), "not valid before positioning");
        it.seek_to_first().unwrap();
        assert!(!it.valid());
        it.seek(&ik(b"a", 1)).unwrap();
        assert!(!it.valid());
        it.next().unwrap();
        assert!(!it.valid());
    }

    #[test]
    fn tombstones_are_entries_too() {
        let m = Arc::new(Memtable::new());
        m.insert(2, Delete, b"k", b"");
        let mut it = MemIter::new(m);
        it.seek_to_first().unwrap();
        assert_eq!(
            it.key(),
            InternalKey::new(b"k", 2, ValueKind::Delete).encode()
        );
        assert_eq!(it.value(), b"");
    }
}
