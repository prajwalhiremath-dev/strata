//! Tuning knobs passed to [`crate::Db::open`].

use crate::sstable::TableOptions;
use crate::{Error, Result};

/// When the write-ahead log is synced (made durable) during writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPolicy {
    /// Sync after every write call. A write that returns `Ok` survives a
    /// crash. Slowest: every write waits for the disk (see chapter 00).
    Always,
    /// Sync after every `n`-th write call. A crash can lose up to `n - 1`
    /// acknowledged writes (but never part of a batch). `n` must be ≥ 1.
    EveryN(u32),
    /// Never sync during writes (only on `close`). A crash can lose any
    /// writes since the last sync; what survives is still a prefix of the
    /// history with whole batches. Fastest.
    Never,
}

/// Database options. Use `Options::default()` and override fields as needed.
#[derive(Debug, Clone)]
pub struct Options {
    /// Approximate memtable size (bytes) at which it is frozen and flushed to
    /// disk as an L0 table. Bigger means fewer, larger files but more memory
    /// and a longer WAL replay after a crash. Default: 4 MiB.
    pub memtable_size: usize,

    /// Durability vs speed trade-off for writes. Default: `Always`.
    pub sync: SyncPolicy,

    /// If true, `open` fails with `Error::Corruption` when a log is damaged
    /// *in the middle* (valid records after the damage). If false, recovery
    /// keeps everything before the damage and discards the rest
    /// ("point-in-time recovery"). A torn tail from a crash is never an
    /// error either way. Default: false.
    pub paranoid_checks: bool,

    /// How tables are laid out: block size, restart interval, bloom filter
    /// bits per key (chapters 03 and 04).
    pub table: TableOptions,

    /// When and how tables are merged down the levels (chapter 07).
    pub compaction: CompactionOptions,

    /// Once the manifest file reaches this many bytes, the next edit starts
    /// a new manifest holding one snapshot of the whole state. Default:
    /// 4 MiB.
    pub max_manifest_size: u64,
}

/// Leveled compaction settings (chapter 07). Level `n >= 1` is allowed
/// about `level1_size * level_multiplier^(n-1)` bytes; L0 is allowed
/// `l0_trigger` tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOptions {
    /// Compact after every flush while some level is over its target.
    /// [`crate::Db::compact`] works either way. Default: true.
    pub auto: bool,
    /// L0's score is its table count divided by this. Default: 4.
    pub l0_trigger: usize,
    /// L1's target size in bytes. Default: 10 MiB.
    pub level1_size: u64,
    /// Each deeper level's target is this many times the one above. A
    /// bigger multiplier means fewer levels but more rewriting per level.
    /// Default: 10.
    pub level_multiplier: u64,
    /// Compaction cuts its output tables at about this size. Default:
    /// 2 MiB.
    pub table_target_size: u64,
}

impl Default for CompactionOptions {
    fn default() -> Self {
        CompactionOptions {
            auto: true,
            l0_trigger: 4,
            level1_size: 10 * 1024 * 1024,
            level_multiplier: 10,
            table_target_size: 2 * 1024 * 1024,
        }
    }
}

impl CompactionOptions {
    pub(crate) fn validate(&self) -> Result<()> {
        let bad = |what: &str, rule: &str| {
            Err(Error::InvalidArgument(format!(
                "compaction {what} must be {rule}"
            )))
        };
        if self.l0_trigger == 0 {
            return bad("l0_trigger", "at least 1");
        }
        if self.level1_size == 0 {
            return bad("level1_size", "at least 1");
        }
        if self.level_multiplier < 2 {
            return bad("level_multiplier", "at least 2");
        }
        if self.table_target_size == 0 {
            return bad("table_target_size", "at least 1");
        }
        Ok(())
    }

    #[allow(dead_code)] // TEMP(M7 Task 3): used once compaction is wired in
    /// Target size in bytes of level `level >= 1` (saturating).
    pub(crate) fn target(&self, level: usize) -> u64 {
        let mut t = self.level1_size;
        for _ in 1..level {
            t = t.saturating_mul(self.level_multiplier);
        }
        t
    }
}

impl Default for Options {
    fn default() -> Self {
        Options {
            memtable_size: 4 * 1024 * 1024,
            sync: SyncPolicy::Always,
            paranoid_checks: false,
            table: TableOptions::default(),
            compaction: CompactionOptions::default(),
            max_manifest_size: 4 * 1024 * 1024,
        }
    }
}
