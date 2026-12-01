//! The public `Db` handle.
//!
//! **Where data lives.** Newest first:
//!
//! - `mem`: the memtable new writes go into;
//! - `imm`: a full memtable being written to disk (only during a flush);
//! - `version`: the live tables per level, as the manifest records them. L0
//!   tables may overlap in key range, so a read checks each, newest first;
//!   deeper levels don't, so a read binary-searches each (chapter 06).
//!
//! These three form one [`ReadState`], swapped as a whole behind an
//! `RwLock<Arc<_>>`. A reader clones the `Arc` and searches without holding
//! any lock; a flush builds a new `ReadState` and swaps it in. Holding the
//! read state holds its `Version`, which keeps its tables from being
//! deleted (see [`crate::version`]).
//!
//! **Write path** (under the writer mutex), in this exact order:
//!
//! 1. validate the whole batch (nothing is applied if any key/value is bad)
//! 2. refuse if closed or poisoned
//! 3. if the memtable is full, flush it first ([`flush`]), then compact
//!    while some level is over its target ([`compact`], chapter 07)
//! 4. assign consecutive sequence numbers
//! 5. append the encoded batch to the WAL, and sync per [`SyncPolicy`]
//! 6. insert every entry into the memtable
//! 7. **publish** by storing the last seqno into `visible_seqno`
//!
//! The log comes first so that anything a reader could ever see is already in
//! the log. If step 5 fails the database is *poisoned*: the log may now end in
//! a partial record, and a later write appended after it would be lost on
//! recovery, so further writes are refused (chapter 02).
//!
//! **Open path**: see [`recovery`]. The manifest says which tables are live
//! and which logs still need replaying; the replay is written to a table,
//! a new manifest is written, and `CURRENT` is pointed at it.

mod compact;
pub(crate) mod files;
mod flush;
mod recovery;

use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};

use crate::DbIter;
use crate::batch::{BatchOp, MAX_VALUE_LEN, WriteBatch};
use crate::compaction::pick::whole_level;
use crate::fs::{FileLock, FileSystem, OsFs, SimFs};
use crate::key::{MAX_SEQNO, SeqNo, ValueKind};
use crate::memtable::{Lookup, Memtable};
use crate::options::{Options, SyncPolicy};
use crate::version::NUM_LEVELS;
use crate::version::set::{Version, VersionSet};
use crate::wal::WalWriter;
use crate::{Error, Result};

/// Longest accepted key. Tables could store keys up to `u32::MAX` bytes, but
/// every index entry holds a whole key, so huge keys make huge indexes; 64 KiB
/// is far beyond any sensible key.
pub const MAX_KEY_LEN: usize = 65_535;

const LOCK_FILE: &str = "LOCK";

/// A handle to an open database. Cheap to clone; clones share the same data
/// and can be sent to other threads.
#[derive(Clone)]
pub struct Db {
    inner: Arc<DbInner>,
}

/// Every place a read must look, newest first. Immutable once published.
pub(crate) struct ReadState {
    pub(crate) mem: Arc<Memtable>,
    pub(crate) imm: Option<Arc<Memtable>>,
    pub(crate) version: Arc<Version>,
}

struct DbInner {
    options: Options,
    fs: Arc<dyn FileSystem>,
    dir: PathBuf,
    /// Replaced (never mutated) under the writer lock.
    state: RwLock<Arc<ReadState>>,
    /// Serialises writers and owns the log.
    writer: Mutex<Writer>,
    /// Last sequence number whose batch is fully applied. Readers use it as
    /// their snapshot.
    visible_seqno: AtomicU64,
    /// Shared with every open `DbIter`, which reports `Closed` once set.
    closed: Arc<AtomicBool>,
}

struct Writer {
    /// Last *assigned* sequence number.
    last_seqno: SeqNo,
    wal: WalWriter,
    /// The live files, the manifest, and the file-number counter.
    versions: VersionSet,
    writes_since_sync: u32,
    /// Set after a failed log append/sync; further writes are refused.
    poisoned: Option<String>,
    /// Held while open; dropping it releases the directory lock.
    lock: Option<Box<dyn FileLock>>,
    /// Per level: the largest key of its last compaction, where the next
    /// one starts (round-robin). In memory only; empty at open.
    pointers: [Vec<u8>; NUM_LEVELS],
    /// Counters since open, for [`Db::stats`].
    stats: Counters,
}

#[derive(Default)]
struct Counters {
    flush_bytes: u64,
    compaction_bytes_read: u64,
    compaction_bytes_written: u64,
    compactions: u64,
    trivial_moves: u64,
}

/// What [`Db::stats`] reports: the shape of the tree now, and how much
/// work flushes and compactions have done since the database was opened.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Tables and bytes per level, L0 first.
    pub levels: [LevelStats; NUM_LEVELS],
    /// Bytes of tables written by flushes.
    pub flush_bytes: u64,
    /// Bytes of input tables compactions read (trivial moves read nothing).
    pub compaction_bytes_read: u64,
    /// Bytes of output tables compactions wrote.
    pub compaction_bytes_written: u64,
    /// Compactions that rewrote tables.
    pub compactions: u64,
    /// Compactions that only moved one table down a level.
    pub trivial_moves: u64,
}

/// One level in [`Stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LevelStats {
    pub tables: usize,
    pub bytes: u64,
}

impl Db {
    /// Open (or create) the database in directory `path` on the real disk.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Db> {
        Self::open_with_fs(path, options, Arc::new(OsFs))
    }

    /// Open a database that lives only in memory. Nothing is ever written to
    /// disk; everything is lost when the `Db` is dropped.
    pub fn open_in_memory(options: Options) -> Result<Db> {
        Self::open_with_fs("/strata-in-memory", options, Arc::new(SimFs::new()))
    }

    /// Open using a specific [`FileSystem`] (tests use [`SimFs`] to simulate
    /// crashes).
    pub fn open_with_fs(
        path: impl AsRef<Path>,
        options: Options,
        fs: Arc<dyn FileSystem>,
    ) -> Result<Db> {
        if options.sync == SyncPolicy::EveryN(0) {
            return Err(Error::InvalidArgument("SyncPolicy::EveryN(0)".into()));
        }
        // Checked now, not at the first flush: a bad option there would
        // poison a database that had been accepting writes.
        options.table.validate()?;
        options.compaction.validate()?;
        if options.max_manifest_size == 0 {
            return Err(Error::InvalidArgument(
                "max_manifest_size must be at least 1".into(),
            ));
        }
        let dir = path.as_ref().to_path_buf();
        fs.create_dir_all(&dir)?;
        let lock = fs.lock(&dir.join(LOCK_FILE))?;
        let r = recovery::recover(fs.as_ref(), &dir, &options)?;

        Ok(Db {
            inner: Arc::new(DbInner {
                options,
                fs,
                dir,
                state: RwLock::new(Arc::new(r.state)),
                writer: Mutex::new(Writer {
                    last_seqno: r.last_seqno,
                    wal: r.wal,
                    versions: r.versions,
                    writes_since_sync: 0,
                    poisoned: None,
                    lock: Some(lock),
                    pointers: Default::default(),
                    stats: Counters::default(),
                }),
                visible_seqno: AtomicU64::new(r.last_seqno),
                closed: Arc::new(AtomicBool::new(false)),
            }),
        })
    }

    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let mut b = WriteBatch::new();
        b.put(key, value);
        self.write(b)
    }

    /// Delete `key`. Deleting a key that does not exist is not an error.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        let mut b = WriteBatch::new();
        b.delete(key);
        self.write(b)
    }

    /// Apply every operation in `batch` atomically and durably (per the
    /// configured [`SyncPolicy`]).
    pub fn write(&self, batch: WriteBatch) -> Result<()> {
        for op in &batch.ops {
            validate(op)?;
        }

        let mut w = self.inner.writer.lock();
        // Checked under the lock: `close` takes the same lock.
        self.check_open()?;
        if let Some(reason) = &w.poisoned {
            return Err(Error::Poisoned(reason.clone()));
        }
        if batch.is_empty() {
            return Ok(());
        }
        // Flush *before* logging: if the flush fails, this batch was never
        // logged or applied, and the caller gets the error.
        let mem_size = self.inner.state.read().mem.approximate_size();
        if mem_size > 0 && mem_size >= self.inner.options.memtable_size {
            flush::flush_locked(&self.inner, &mut w)?;
        }
        let count = batch.len() as u64;
        if w.last_seqno + count > MAX_SEQNO {
            return Err(Error::InvalidArgument("sequence numbers exhausted".into()));
        }
        let first = w.last_seqno + 1;

        // Log first. Any failure poisons the database.
        let logged = w.wal.add_record(&batch.encode(first)).and_then(|()| {
            let sync_now = match self.inner.options.sync {
                SyncPolicy::Always => true,
                SyncPolicy::EveryN(n) => {
                    w.writes_since_sync += 1;
                    w.writes_since_sync >= n
                }
                SyncPolicy::Never => false,
            };
            if sync_now {
                w.writes_since_sync = 0;
                w.wal.sync()?;
            }
            Ok(())
        });
        if let Err(e) = logged {
            w.poisoned = Some(e.to_string());
            return Err(e);
        }

        // The memtable only changes under the writer lock, which we hold.
        let mem = self.inner.state.read().mem.clone();
        for (i, op) in batch.ops.iter().enumerate() {
            apply(&mem, first + i as u64, op);
        }
        w.last_seqno += count;
        // Publish: everything inserted above "happens before" any reader that
        // observes this value with Acquire.
        self.inner
            .visible_seqno
            .store(w.last_seqno, Ordering::Release);
        Ok(())
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.check_open()?;
        let (snapshot, state) = self.read_view();
        for mem in std::iter::once(&state.mem).chain(&state.imm) {
            match mem.get(key, snapshot) {
                Lookup::Found(v) => return Ok(Some(v)),
                Lookup::Deleted => return Ok(None), // hides every older source
                Lookup::NotFound => {}
            }
        }
        match state.version.get(key, snapshot)? {
            Lookup::Found(v) => Ok(Some(v)),
            Lookup::Deleted | Lookup::NotFound => Ok(None),
        }
    }

    /// All live key/value pairs with keys inside the bounds, in key order,
    /// collected into a `Vec`. [`Db::iter`] streams the same rows.
    pub fn scan(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.iter(start, end)?.collect()
    }

    /// A streaming iterator over the live key/value pairs with keys inside
    /// the bounds, in key order, as of now: later writes, deletes and
    /// flushes don't change what it returns. It holds one entry per source
    /// in memory, not the whole range.
    ///
    /// Creating it reads the first block of each source, so it can fail
    /// with an I/O error or `Corruption`; later errors come from `next`,
    /// once, after which it returns `None`.
    ///
    /// ```
    /// use std::ops::Bound::{Included, Unbounded};
    /// let db = strata::Db::open_in_memory(strata::Options::default())?;
    /// db.put(b"a", b"1")?;
    /// db.put(b"b", b"2")?;
    /// let mut it = db.iter(Included(b"b"), Unbounded)?;
    /// db.put(b"c", b"3")?; // after the iterator: not seen
    /// assert_eq!(it.next().transpose()?, Some((b"b".to_vec(), b"2".to_vec())));
    /// assert!(it.next().is_none());
    /// # Ok::<(), strata::Error>(())
    /// ```
    pub fn iter(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<DbIter> {
        self.check_open()?;
        let (snapshot, state) = self.read_view();
        DbIter::new(state, snapshot, start, end, self.inner.closed.clone())
    }

    /// A snapshot seqno and the sources to search, taken **together**,
    /// under one read guard on the state, so no flush or compaction can
    /// install a new state between the two loads.
    ///
    /// Until milestone 7 it was enough to load the seqno first, because
    /// entries only moved from newer sources to older ones (chapter 04).
    /// Compaction breaks that: it *deletes* versions a newer one shadows.
    /// Without the guard, a reader could load snapshot 8; a writer could
    /// then put `k@9`, flush, and compact away the older `k@5`; and the
    /// reader would load a state holding only `k@9`, which it may not see,
    /// and answer "not found" for a key that always existed.
    ///
    /// With the guard:
    ///
    /// - every state installed before we took it holds everything at or
    ///   below the seqno (writers insert into the current memtable, and a
    ///   flush keeps `imm` until its table is in the version);
    /// - compaction runs under the writer lock, where every assigned seqno
    ///   is already published, and drops only versions shadowed by one at
    ///   or below that seqno, so any snapshot taken alongside its new state
    ///   still sees the newest version it should.
    fn read_view(&self) -> (SeqNo, Arc<ReadState>) {
        let guard = self.inner.state.read();
        let snapshot = self.inner.visible_seqno.load(Ordering::Acquire);
        (snapshot, guard.clone())
    }

    /// Write the memtable to an L0 table now, and delete its log. Does
    /// nothing if the memtable is empty. A failure poisons the database, as a
    /// failed log write does.
    pub fn flush(&self) -> Result<()> {
        let mut w = self.inner.writer.lock();
        self.check_open()?;
        if let Some(reason) = &w.poisoned {
            return Err(Error::Poisoned(reason.clone()));
        }
        if self.inner.state.read().mem.is_empty() {
            return Ok(());
        }
        flush::flush_locked(&self.inner, &mut w)
    }

    /// Merge everything into one level: flush the memtable, then compact
    /// each non-empty level below the deepest one wholly into the next.
    /// Everything rewritten loses its shadowed versions, and the last step,
    /// with nothing deeper, drops its tombstones too. Tables already at the
    /// deepest level that nothing above overlaps aren't rewritten, so a
    /// tombstone a trivial move carried there stays. Runs whether or not
    /// automatic compaction is on. A failure before a compaction's commit point
    /// returns the error without poisoning (chapter 07).
    pub fn compact(&self) -> Result<()> {
        let mut w = self.inner.writer.lock();
        self.check_open()?;
        if let Some(reason) = &w.poisoned {
            return Err(Error::Poisoned(reason.clone()));
        }
        if !self.inner.state.read().mem.is_empty() {
            flush::flush_locked(&self.inner, &mut w)?;
        }
        let bottom = {
            let v = w.versions.current(); // dropped before compacting
            (1..NUM_LEVELS)
                .rev()
                .find(|&l| !v.files(l).is_empty())
                .unwrap_or(1)
        };
        for level in 0..bottom {
            // Bound first: a temporary in the `if let` would stay alive
            // through the compaction and keep its inputs from deletion.
            let c = whole_level(&w.versions.current(), level);
            if let Some(c) = c {
                compact::run_compaction(&self.inner, &mut w, c)?;
            }
        }
        Ok(())
    }

    /// The tree's shape and the work done since open (chapter 07).
    pub fn stats(&self) -> Stats {
        let w = self.inner.writer.lock();
        let v = w.versions.current();
        let mut levels = [LevelStats::default(); NUM_LEVELS];
        for (l, s) in levels.iter_mut().enumerate() {
            *s = LevelStats {
                tables: v.files(l).len(),
                bytes: v.level_bytes(l),
            };
        }
        Stats {
            levels,
            flush_bytes: w.stats.flush_bytes,
            compaction_bytes_read: w.stats.compaction_bytes_read,
            compaction_bytes_written: w.stats.compaction_bytes_written,
            compactions: w.stats.compactions,
            trivial_moves: w.stats.trivial_moves,
        }
    }

    /// Sync the log, release the directory lock and close. Further operations
    /// return [`Error::Closed`]. Closing twice is allowed.
    pub fn close(&self) -> Result<()> {
        let mut w = self.inner.writer.lock();
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let synced = if w.poisoned.is_none() {
            w.wal.sync()
        } else {
            Ok(())
        };
        self.inner.closed.store(true, Ordering::Release);
        w.lock = None; // release the directory lock
        synced
    }

    fn check_open(&self) -> Result<()> {
        if self.inner.closed.load(Ordering::Acquire) {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }
}

fn validate(op: &BatchOp) -> Result<()> {
    let key = op.key();
    if key.is_empty() {
        return Err(Error::InvalidArgument("key must not be empty".into()));
    }
    if key.len() > MAX_KEY_LEN {
        return Err(Error::InvalidArgument(format!(
            "key is {} bytes; the limit is {MAX_KEY_LEN}",
            key.len()
        )));
    }
    if let BatchOp::Put { value, .. } = op
        && value.len() > MAX_VALUE_LEN
    {
        return Err(Error::InvalidArgument(format!(
            "value is {} bytes; the limit is {MAX_VALUE_LEN}",
            value.len()
        )));
    }
    Ok(())
}

pub(crate) fn apply(memtable: &Memtable, seqno: SeqNo, op: &BatchOp) {
    match op {
        BatchOp::Put { key, value } => memtable.insert(seqno, ValueKind::Put, key, value),
        BatchOp::Delete { key } => memtable.insert(seqno, ValueKind::Delete, key, &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log entry the manifest says is already in a table (seqno at or
    /// below its last sequence) means the logs and the manifest disagree.
    #[test]
    fn replay_rejects_entry_covered_by_manifest() {
        let fs = SimFs::new();
        let dir = Path::new("/db");
        let db = Db::open_with_fs(dir, Options::default(), Arc::new(fs.clone())).unwrap();
        db.put(b"k", b"v").unwrap(); // seqno 1
        db.flush().unwrap(); // the manifest's last sequence is now 1
        db.close().unwrap();
        drop(db);
        let log = fs
            .list(dir)
            .unwrap()
            .into_iter()
            .find(|n| n.ends_with(".log"))
            .unwrap();
        let mut wal = WalWriter::new(fs.create(&dir.join(&log)).unwrap());
        let mut batch = WriteBatch::new();
        batch.put(b"k", b"stale");
        wal.add_record(&batch.encode(1)).unwrap(); // seqno 1 again
        wal.sync().unwrap();

        let err = Db::open_with_fs(dir, Options::default(), Arc::new(fs.clone()))
            .err()
            .expect("open must fail");
        assert!(
            matches!(&err, Error::Corruption(m) if m.contains("already covered")),
            "{err:?}"
        );
    }

    /// A record whose checksum is valid but whose sequence numbers are out of
    /// range must be reported as corruption, not overflow / panic. Planted in
    /// the live log of a real database, so that it's the replay that fails,
    /// not a missing `CURRENT`.
    #[test]
    fn replay_rejects_out_of_range_seqno() {
        let fs = SimFs::new();
        let dir = Path::new("/db");
        let db = Db::open_with_fs(dir, Options::default(), Arc::new(fs.clone())).unwrap();
        db.close().unwrap();
        drop(db);
        let log = fs
            .list(dir)
            .unwrap()
            .into_iter()
            .find(|n| n.ends_with(".log"))
            .unwrap();
        let mut wal = WalWriter::new(fs.create(&dir.join(&log)).unwrap());
        let mut batch = WriteBatch::new();
        batch.put(b"a", b"1").put(b"b", b"2");
        wal.add_record(&batch.encode(u64::MAX - 1)).unwrap();
        wal.sync().unwrap();

        let result = Db::open_with_fs(dir, Options::default(), Arc::new(fs.clone()));
        let err = result.err().expect("open must fail");
        assert!(
            matches!(&err, Error::Corruption(m) if m.contains("out-of-range")),
            "{err:?}"
        );
    }
}
