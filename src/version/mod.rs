//! Which files make up the database: versions, edits and the manifest.
//!
//! - A [`VersionEdit`] is one change: tables added or removed, plus where
//!   the log, file-number and sequence counters stand.
//! - The **manifest** (`MANIFEST-{n}`) is a log of edits in the WAL record
//!   format. Replaying it from the start rebuilds the current state.
//! - `CURRENT` names the live manifest, and is replaced by atomic rename.
//!
//! Chapter 05 walks through every piece.

mod edit;
pub(crate) mod manifest;
pub(crate) mod set;
pub(crate) mod state;

pub use edit::{FileMeta, NUM_LEVELS, VersionEdit};
pub use manifest::read_manifest;
