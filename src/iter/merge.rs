//! [`MergingIter`]: one sorted stream out of many sorted cursors.

use std::cmp::Ordering;

use super::InternalIterator;
use crate::Result;
use crate::key::compare_encoded;

/// A k-way merge. The current entry is the smallest current entry of any
/// child, so stepping costs `O(log k)` for `k` children.
///
/// `heap` is a binary min-heap of the indices of the children that are
/// valid, ordered by their current keys. Two children never hold the same
/// internal key (every write has its own seqno), but ties are broken by
/// child index anyway, so the order never depends on the heap's history.
pub(crate) struct MergingIter {
    children: Vec<Box<dyn InternalIterator>>,
    heap: Vec<usize>,
    entries: u64,
}

impl MergingIter {
    /// A merge of `children`. Not valid until positioned.
    pub(crate) fn new(children: Vec<Box<dyn InternalIterator>>) -> MergingIter {
        MergingIter {
            children,
            heap: Vec::new(),
            entries: 0,
        }
    }

    /// Positions produced so far: each valid entry reached by a `seek*` or
    /// a `next`. With one `seek` and a full walk, that's every internal
    /// entry the merge passed over (chapter 06's read amplification).
    pub(crate) fn entries_examined(&self) -> u64 {
        self.entries
    }

    /// Number of children.
    pub(crate) fn len(&self) -> usize {
        self.children.len()
    }

    fn less(&self, a: usize, b: usize) -> bool {
        compare_encoded(self.children[a].key(), self.children[b].key())
            .then(a.cmp(&b))
            .is_lt()
    }

    fn sift_down(&mut self, mut i: usize) {
        let n = self.heap.len();
        loop {
            let (l, r) = (2 * i + 1, 2 * i + 2);
            let mut smallest = i;
            if l < n && self.less(self.heap[l], self.heap[smallest]) {
                smallest = l;
            }
            if r < n && self.less(self.heap[r], self.heap[smallest]) {
                smallest = r;
            }
            if smallest == i {
                return;
            }
            self.heap.swap(i, smallest);
            i = smallest;
        }
    }

    /// Rebuild the heap from every valid child (after a `seek*`).
    fn rebuild(&mut self) {
        self.heap = (0..self.children.len())
            .filter(|&i| self.children[i].valid())
            .collect();
        for i in (0..self.heap.len() / 2).rev() {
            self.sift_down(i);
        }
        self.count();
    }

    fn count(&mut self) {
        if self.valid() {
            self.entries += 1;
        }
    }
}

impl InternalIterator for MergingIter {
    fn valid(&self) -> bool {
        !self.heap.is_empty()
    }

    fn key(&self) -> &[u8] {
        self.children[self.heap[0]].key()
    }

    fn value(&self) -> &[u8] {
        self.children[self.heap[0]].value()
    }

    fn seek_to_first(&mut self) -> Result<()> {
        self.heap.clear();
        for child in &mut self.children {
            child.seek_to_first()?;
        }
        self.rebuild();
        Ok(())
    }

    fn seek(&mut self, target: &[u8]) -> Result<()> {
        self.heap.clear();
        for child in &mut self.children {
            child.seek(target)?;
        }
        self.rebuild();
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        let Some(&top) = self.heap.first() else {
            return Ok(());
        };
        self.children[top].next()?;
        if !self.children[top].valid() {
            // That child is used up: the last leaf takes its place.
            self.heap.swap_remove(0);
        }
        if !self.heap.is_empty() {
            self.sift_down(0);
        }
        self.count();
        Ok(())
    }
}

impl std::fmt::Debug for MergingIter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergingIter")
            .field("children", &self.children.len())
            .field("valid", &self.heap.len())
            .finish()
    }
}

/// `Ordering` of two encoded keys, for tests that build sorted inputs.
#[cfg(test)]
fn by_key(a: &(Vec<u8>, Vec<u8>), b: &(Vec<u8>, Vec<u8>)) -> Ordering {
    compare_encoded(&a.0, &b.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use crate::iter::testutil::VecIter;
    use crate::key::{InternalKey, ValueKind};
    use proptest::prelude::*;

    type Entry = (Vec<u8>, Vec<u8>);

    fn ik(user: &[u8], seq: u64) -> Vec<u8> {
        InternalKey::new(user, seq, ValueKind::Put).encode()
    }

    fn merge_of(children: Vec<Vec<Entry>>) -> MergingIter {
        MergingIter::new(
            children
                .into_iter()
                .map(|mut c| {
                    c.sort_by(by_key);
                    Box::new(VecIter::new(c)) as Box<dyn InternalIterator>
                })
                .collect(),
        )
    }

    fn walk(it: &mut MergingIter) -> Vec<Entry> {
        let mut out = Vec::new();
        while it.valid() {
            out.push((it.key().to_vec(), it.value().to_vec()));
            it.next().unwrap();
        }
        out
    }

    #[derive(Debug, Clone)]
    enum Op {
        First,
        Seek(Vec<u8>, u64),
        Next,
    }

    fn arb_op() -> impl Strategy<Value = Op> {
        prop_oneof![
            1 => Just(Op::First),
            2 => (proptest::collection::vec(0u8..3, 0..3), 0u64..250)
                .prop_map(|(k, s)| Op::Seek(k, s)),
            6 => Just(Op::Next),
        ]
    }

    proptest! {
        #[test]
        fn merge_matches_sorted_union(
            // Each entry: a user key and the child it goes to. Its position
            // is its seqno, so no internal key repeats across children, while
            // one user key often has versions in several children.
            placed in proptest::collection::vec(
                (proptest::collection::vec(0u8..3, 1..3), 0usize..8),
                0..240,
            ),
            n_children in 0usize..=8,
            ops in proptest::collection::vec(arb_op(), 0..60),
        ) {
            let mut children: Vec<Vec<Entry>> = vec![Vec::new(); n_children];
            let mut union: Vec<Entry> = Vec::new();
            for (seq, (user, child)) in placed.iter().enumerate() {
                if n_children == 0 || children[child % n_children].len() >= 30 {
                    continue;
                }
                let e = (ik(user, seq as u64 + 1), vec![*child as u8]);
                children[child % n_children].push(e.clone());
                union.push(e);
            }
            union.sort_by(by_key);
            let mut it = merge_of(children);
            let mut pos: Option<usize> = None; // None: not yet positioned
            for op in ops {
                match op {
                    Op::First => {
                        it.seek_to_first().unwrap();
                        pos = Some(0);
                    }
                    Op::Seek(user, seq) => {
                        let t = ik(&user, seq);
                        it.seek(&t).unwrap();
                        pos = Some(union.partition_point(|(k, _)| compare_encoded(k, &t).is_lt()));
                    }
                    Op::Next => {
                        it.next().unwrap();
                        if let Some(p) = pos.as_mut() && *p < union.len() {
                            *p += 1;
                        }
                    }
                }
                match pos.filter(|&p| p < union.len()) {
                    Some(p) => {
                        prop_assert!(it.valid());
                        prop_assert_eq!(it.key(), union[p].0.as_slice());
                        prop_assert_eq!(it.value(), union[p].1.as_slice());
                    }
                    None => prop_assert!(!it.valid()),
                }
            }
        }
    }

    #[test]
    fn no_children() {
        let mut it = merge_of(vec![]);
        assert!(!it.valid());
        it.seek_to_first().unwrap();
        assert!(!it.valid());
        it.seek(&ik(b"a", 1)).unwrap();
        assert!(!it.valid());
        it.next().unwrap();
        assert!(!it.valid());
        assert_eq!(it.len(), 0);
    }

    #[test]
    fn all_children_empty() {
        let mut it = merge_of(vec![vec![], vec![], vec![]]);
        it.seek_to_first().unwrap();
        assert!(!it.valid());
        it.seek(&ik(b"a", 1)).unwrap();
        assert!(!it.valid());
        assert_eq!(it.len(), 3);
    }

    #[test]
    fn many_children() {
        let children: Vec<Vec<Entry>> = (0..200u64)
            .rev()
            .map(|i| vec![(ik(format!("k{i:03}").as_bytes(), i + 1), vec![])])
            .collect();
        let mut it = merge_of(children);
        it.seek_to_first().unwrap();
        let keys: Vec<_> = walk(&mut it).into_iter().map(|(k, _)| k).collect();
        let expected: Vec<_> = (0..200u64)
            .map(|i| ik(format!("k{i:03}").as_bytes(), i + 1))
            .collect();
        assert_eq!(keys, expected);
    }

    #[test]
    fn versions_of_one_key_across_children() {
        // Newest first, whichever child holds each version.
        let mut it = merge_of(vec![
            vec![(ik(b"k", 2), b"2".to_vec())],
            vec![(ik(b"k", 7), b"7".to_vec()), (ik(b"z", 1), vec![])],
            vec![(ik(b"k", 5), b"5".to_vec())],
        ]);
        it.seek_to_first().unwrap();
        let keys: Vec<_> = walk(&mut it).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            keys,
            vec![ik(b"k", 7), ik(b"k", 5), ik(b"k", 2), ik(b"z", 1)]
        );
    }

    #[test]
    fn child_error_propagates() {
        let two = || vec![(ik(b"a", 2), vec![]), (ik(b"b", 1), vec![])];
        // Fails on its second move: the `next` after positioning.
        let mut it = MergingIter::new(vec![Box::new(VecIter::new(two()).failing_on(2))]);
        it.seek_to_first().unwrap();
        assert!(matches!(it.next(), Err(Error::Corruption(_))));

        // Fails on its first move: the `seek` itself.
        let mut it = MergingIter::new(vec![
            Box::new(VecIter::new(two())),
            Box::new(VecIter::new(two()).failing_on(1)),
        ]);
        assert!(matches!(it.seek(&ik(b"a", 9)), Err(Error::Corruption(_))));
    }

    #[test]
    fn entries_examined_counts_positions() {
        let mut it = merge_of(vec![
            vec![(ik(b"a", 1), vec![]), (ik(b"c", 3), vec![])],
            vec![(ik(b"b", 2), vec![])],
        ]);
        assert_eq!(it.entries_examined(), 0);
        it.seek_to_first().unwrap();
        assert_eq!(it.entries_examined(), 1);
        walk(&mut it);
        assert_eq!(it.entries_examined(), 3, "a, b, c; the end is not an entry");
        it.seek(&ik(b"b", 9)).unwrap();
        assert_eq!(it.entries_examined(), 4);
        it.seek(&ik(b"z", 9)).unwrap();
        assert_eq!(
            it.entries_examined(),
            4,
            "a seek past the end produces nothing"
        );
    }
}
