//! Cursors over internal entries, and the merge that turns many of them into
//! one sorted stream (chapter 06).
//!
//! Every source of data (the memtable, the memtable being flushed, each
//! table, each deeper level) gets a cursor with the same small interface,
//! [`InternalIterator`]. A merging cursor combines any number of them by
//! always stepping the one with the smallest key, and the public
//! [`DbIter`](crate::DbIter) turns that merged stream of versions into user
//! rows.
//!
//! These are cursors, not Rust `Iterator`s: `key` and `value` borrow from
//! the cursor without copying, and every move can fail (a block read, a
//! checksum), so `seek*` and `next` return `Result`.

mod db;
mod level;
mod mem;
mod merge;

pub use db::DbIter;
pub(crate) use level::LevelIter;
pub(crate) use mem::MemIter;
pub(crate) use merge::MergingIter;

use crate::Result;

/// A cursor over encoded internal keys in internal-key order
/// ([`compare_encoded`](crate::key::compare_encoded)).
///
/// A new cursor is not valid until `seek_to_first` or `seek` is called.
/// After a method returns `Err`, the position is unspecified: callers stop
/// using the cursor.
pub(crate) trait InternalIterator: Send {
    fn valid(&self) -> bool;
    /// The current encoded internal key. Only when `valid()`.
    fn key(&self) -> &[u8];
    /// The current value. Only when `valid()`.
    fn value(&self) -> &[u8];
    fn seek_to_first(&mut self) -> Result<()>;
    /// Position at the first entry `>= target` in internal-key order.
    fn seek(&mut self, target: &[u8]) -> Result<()>;
    /// Move to the next entry. A no-op when not valid.
    fn next(&mut self) -> Result<()>;
}

/// Test helpers shared by the cursor tests.
#[cfg(test)]
pub(crate) mod testutil {
    use super::InternalIterator;
    use crate::key::compare_encoded;
    use crate::{Error, Result};

    /// A cursor over a sorted `Vec`, which can be told to fail on its n-th
    /// move (`seek_to_first`, `seek` or `next`, counting from 1).
    pub(crate) struct VecIter {
        entries: Vec<(Vec<u8>, Vec<u8>)>,
        pos: usize,
        moves: usize,
        fail_on: Option<usize>,
    }

    impl VecIter {
        /// `entries` must be sorted by `compare_encoded`.
        pub(crate) fn new(entries: Vec<(Vec<u8>, Vec<u8>)>) -> VecIter {
            let pos = entries.len(); // not valid until positioned
            VecIter {
                entries,
                pos,
                moves: 0,
                fail_on: None,
            }
        }

        pub(crate) fn failing_on(mut self, n: usize) -> VecIter {
            self.fail_on = Some(n);
            self
        }

        fn moved(&mut self) -> Result<()> {
            self.moves += 1;
            if self.fail_on == Some(self.moves) {
                return Err(Error::Corruption("injected cursor failure".into()));
            }
            Ok(())
        }
    }

    impl InternalIterator for VecIter {
        fn valid(&self) -> bool {
            self.pos < self.entries.len()
        }
        fn key(&self) -> &[u8] {
            &self.entries[self.pos].0
        }
        fn value(&self) -> &[u8] {
            &self.entries[self.pos].1
        }
        fn seek_to_first(&mut self) -> Result<()> {
            self.moved()?;
            self.pos = 0;
            Ok(())
        }
        fn seek(&mut self, target: &[u8]) -> Result<()> {
            self.moved()?;
            self.pos = self
                .entries
                .partition_point(|(k, _)| compare_encoded(k, target).is_lt());
            Ok(())
        }
        fn next(&mut self) -> Result<()> {
            if self.valid() {
                self.moved()?;
                self.pos += 1;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sstable::{Table, TableIter};
    use std::sync::Arc;

    fn assert_send<T: Send>() {}

    #[test]
    fn iterators_are_send() {
        assert_send::<MemIter>();
        assert_send::<TableIter<Arc<Table>>>();
        assert_send::<Box<dyn InternalIterator>>();
    }
}
