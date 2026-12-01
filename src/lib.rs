//! # strata
//!
//! strata is an embedded key-value storage engine built on a log-structured
//! merge-tree (LSM). Writes go to an append-only log and an in-memory sorted
//! table; full tables are flushed to immutable sorted files on disk, and a
//! background process merges those files level by level. It is written from
//! scratch as a learning project: every layer has a matching chapter in
//! `docs/learn/` explaining what it does and why it is built that way.
//!
//! ```
//! use strata::{Db, Options};
//!
//! let db = Db::open_in_memory(Options::default())?;
//! db.put(b"hello", b"world")?;
//! assert_eq!(db.get(b"hello")?, Some(b"world".to_vec()));
//! # Ok::<(), strata::Error>(())
//! ```

mod batch;
mod coding;
#[allow(dead_code)] // TEMP(M7 Task 3): used once compaction is wired in
mod compaction;
mod db;
mod error;
pub mod fs;
mod iter;
pub mod key;
mod memtable;
mod options;
pub mod sstable;
pub mod version;
mod wal;

pub use batch::{MAX_VALUE_LEN, WriteBatch};
pub use db::{Db, MAX_KEY_LEN};
pub use error::{Error, Result};
pub use iter::DbIter;
pub use options::{CompactionOptions, Options, SyncPolicy};
pub use sstable::TableOptions;
