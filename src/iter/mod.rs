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

mod mem;

pub(crate) use mem::MemIter;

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
