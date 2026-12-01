//! Leveled compaction (chapter 07): merging tables down the levels so that
//! L0 stays small, each deeper level is one sorted run about
//! `level_multiplier` times larger than the one above, and versions no
//! reader can see are dropped on the way.

pub(crate) mod pick;
pub(crate) mod run;

use std::sync::Arc;

use crate::version::set::TableFile;

/// One unit of compaction work.
pub(crate) struct Compaction {
    /// The source level; outputs go to `level + 1`.
    pub(crate) level: usize,
    /// `inputs[0]` at `level`, `inputs[1]` at `level + 1`, each in level
    /// order.
    pub(crate) inputs: [Vec<Arc<TableFile>>; 2],
    /// One source table with nothing under it: it changes level without
    /// being rewritten.
    pub(crate) trivial_move: bool,
}
