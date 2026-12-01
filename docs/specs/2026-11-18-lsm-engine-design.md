# strata: Embedded LSM Storage Engine, Design

*Working name. Status: draft, awaiting approval.*

## 1. Intent and why

We're building an embedded key-value storage engine in Rust, based on the **log-structured merge-tree (LSM)** design used by RocksDB, LevelDB, Cassandra and many others. It serves three goals equally:

1. **Understanding.** You should be able to explain every layer, from "`put` returns" down to "the bytes are durable on disk", and why each layer exists.
2. **Portfolio.** A clean repo with a readable commit history, real tests, crash/fault testing, honest benchmarks and good docs.
3. **Interviews.** The material covers the storage-engine questions that come up in database and systems interviews: write amplification, compaction strategies, bloom filters, fsync semantics, MVCC snapshots, and recovery.

"Embedded" means it's a library linked into your program, like SQLite or RocksDB, not a network server.

## 2. Goals, non-goals, anti-goals

**Goals**
- Public API: `open`, `put`, `get`, `delete`, atomic `WriteBatch`, `snapshot`, range `scan` (iterator), `flush`, `close`.
- Durable writes through a write-ahead log (WAL), with a configurable sync policy.
- On-disk sorted tables (SSTables) with block index, bloom filter and checksums.
- Leveled compaction running in the background.
- Point-in-time snapshots (MVCC via sequence numbers).
- Concurrent readers and writers. Group commit batches many writers into one disk sync.
- Crash recovery that's proven by tests, including torn writes and lost unsynced data.
- Benchmarks with a reproducible method, plus an optional comparison against RocksDB.

**Non-goals** (explicitly out of scope; mentioned in docs as "how you'd extend it")
- Network server or replication. The Raft project covers that.
- Multi-key transactions beyond atomic batches. No optimistic or pessimistic transactions.
- Column families, TTL, merge operators, compression codecs. Compression may be an optional stretch.
- Windows support.

**Anti-goals** (failure even if it "works")
- Code you can't explain. Every non-obvious choice gets a "why" in the learning chapter.
- Benchmarks presented without method, or tuned to make comparisons look good.
- Copying another project's layout, wording or claims.
- A big-bang commit history. Each milestone must read as its own step.

## 3. Constraints

- Rust stable (1.95 on this machine). macOS is the development platform; code should also work on Linux.
- **macOS durability caveat:** plain `fsync` on macOS doesn't guarantee data reaches stable storage. Rust's `File::sync_all` uses `F_FULLFSYNC` on Apple platforms, which is real but slow. Durable-write benchmark numbers will therefore differ from Linux numbers. The benchmark docs state this.
- Minimal, well-known dependencies. Every dependency is justified in its chapter:
  - `crc32fast` (checksums)
  - `parking_lot` (locks)
  - `crossbeam-channel` (background work queue)
  - `thiserror` (error type)
  - Dev-only: `proptest` (property tests), `criterion` (micro-benchmarks), `tempfile`.
  - Optional: `rocksdb`, behind a `bench-rocksdb` feature, because it's a heavy native C++ build.
- We hand-write the core data structures: WAL format, SSTable format, bloom filter, manifest, compaction. That's the point of the exercise.

## 4. Approaches considered

| Approach | Trade-off | Verdict |
|---|---|---|
| **LSM tree (LevelDB/RocksDB style)** | Fast writes (sequential I/O) and good compression. Reads may touch several files, which bloom filters mitigate. Background compaction costs write amplification. | **Chosen.** It's what the goal asks for, and it's the most common interview topic. |
| B+tree (like SQLite, InnoDB) | Faster, predictable reads; in-place updates; harder crash safety (needs a WAL anyway, plus page management). | Rejected for this project. The docs will compare it, because "LSM vs B-tree" is a classic interview question. |
| Bitcask (log + in-memory hash index) | Very simple and fast point reads, but no range scans, and all keys must fit in RAM. | Rejected: too small in scope. We'll mention it as the simplest log-structured design. |

**Build approach (chosen by you): staged milestones.** Each milestone has code + tests, a learning chapter, interview Q&A, and a stop point.

## 5. Architecture

![strata architecture](strata-architecture.svg)

**How to read it:**
- **Write (orange).** The write goes to the WAL on disk first (W1), so a crash can't lose it. Then it goes to the in-memory memtable (W2).
- **Read (blue, R1 → R5).** A read checks the newest data first and stops at the first match: memtable, then the frozen memtable, then L0, L1, L2….
- **Background threads (purple).** They flush full memtables to L0 and compact each level down into the next.
- **MANIFEST.** It records which SSTable files are live at which level.
- **FileSystem trait.** All I/O goes through it, so tests can swap in a fake disk that "crashes".

Text version of the same picture:

```
            put / delete / write_batch                  get / scan / snapshot
                     │                                        │
              ┌──────▼──────┐                          ┌──────▼───────┐
              │ Write queue │  group commit            │ Read path    │
              │ (leader     │  (one leader writes      │ memtable →   │
              │  batches)   │   for many writers)      │ immutable →  │
              └──────┬──────┘                          │ L0 → L1 → …  │
          1. append  │  2. insert                      └──────▲───────┘
         ┌───────────▼──┐  ┌──────────────┐                   │
         │ WAL (log file│  │ Memtable     │──full──► Immutable memtable
         │  + CRC)      │  │ (sorted map) │                   │ flush (background)
         └──────────────┘  └──────────────┘                   ▼
                                                     ┌──────────────────┐
     MANIFEST (log of VersionEdits) ◄────────────────│ SSTables in levels│
     CURRENT → which manifest is live                │ L0: overlapping   │
                                                     │ L1+: sorted runs  │
                                                     └────────▲─────────┘
                                                              │ compaction (background)
```

### Key components

**Internal key.** Fixed from milestone 1 because it's painful to retrofit. The format is `user_key ++ (seqno << 8 | kind)`:
- `seqno` is a 56-bit global sequence number.
- `kind` is `Put` or `Delete` (a tombstone).

Ordering is user key ascending, then seqno *descending*, so the newest version of a key sorts first. Snapshots, deletes and compaction all build on this ordering.

**Memtable.** An in-memory sorted map of internal keys. We start with `BTreeMap` behind a lock, because it's simple and obviously correct. A later milestone may swap in a skiplist, with the reason explained. When it exceeds `memtable_size`, it becomes immutable and a new one is created.

**WAL.** Every write batch is appended to the log *before* it's applied to the memtable.
- **Record format:** `[crc32 | length | type | payload]`, split into fixed 32 KB blocks (LevelDB-style), so a torn tail can be detected and skipped.
- **Sync policy:** `Always` (fsync per commit, or per group), `EveryN`, or `Never`.
- One WAL per memtable. It's deleted once that memtable is flushed and recorded in the manifest.

**Storage trait (`Env` / `FileSystem`).** All file I/O goes through a trait that's introduced at the WAL milestone. There are two implementations:
- the real OS filesystem
- `FaultyFs`, in memory, which can simulate a crash (dropping all un-synced bytes), torn writes, failed syncs and I/O errors

This is what makes crash testing possible without pulling the power cord.

**SSTable format.**
- **Data blocks:** about 4 KB, keys prefix-compressed with restart points every 16 keys, so binary search within a block works.
- **Index block:** the last key of each data block, plus its offset.
- **Filter block:** a bloom filter over user keys, about 10 bits/key, roughly 1% false positives.
- **Footer:** offsets of the index and filter blocks, a format version and a magic number.
- Every block carries a CRC.
- Files are immutable once written.

**Version set / manifest.** It's its own milestone because reads across levels, compaction and recovery all depend on it.
- A `Version` is an immutable snapshot of "which SSTables exist at which level".
- Changes are written as `VersionEdit` records to a MANIFEST log, which uses the same record format as the WAL.
- The `CURRENT` file names the live manifest and is updated by atomic rename.
- Readers hold an `Arc<Version>`, so files they're using aren't deleted under them.

**Compaction (leveled).**
- L0 holds freshly flushed tables whose key ranges may overlap.
- From L1 on, each level is one sorted, non-overlapping run, about 10× larger than the level above.
- A background thread picks the level with the highest score (size / target), merges the overlapping files into the next level, drops versions no live snapshot can see, and drops tombstones at the bottom level.
- The chapter covers write, read and space amplification, and compares leveled with tiered/universal compaction.

**Snapshots.** A snapshot records the current seqno. Reads through it ignore entries with a higher seqno. Compaction keeps the newest version at or below each live snapshot.

**Concurrency.**
- **Writers:** queue up and a leader writes the combined batch to the WAL with one sync (group commit), then applies it to the memtable.
- **Readers:** take no write lock. They grab the current memtable/immutable/version references and read.
- **Background work:** one flush thread and one compaction thread, communicating over channels.

**Recovery on `open`:**
1. Read `CURRENT`, then the manifest, to rebuild the Version.
2. Replay the WAL files numbered ≥ the manifest's `log_number` into a memtable.
3. Discard a torn tail record with a bad CRC. Stop at corruption according to the `paranoid` option.
4. Restore the seqno.

**Errors.** One `Error` enum (`Io`, `Corruption`, `InvalidArgument`, `Closed`). Corruption is always reported, never silently ignored, except for the expected torn WAL tail.

**Milestone 2 additions** (decided while planning M2):
- A `LOCK` file in the database directory, held with an OS file lock, so two `Db`s can't open the same directory. A second open returns `Error::AlreadyOpen`.
- `Error::Poisoned`: after a failed WAL append or sync, further writes are refused until reopen. The log may end in a partial record, and a write acknowledged after it could be lost.
- **Checkpoint at open:** after replaying the logs, the recovered memtable is written to a fresh log, synced, and the old logs are deleted. Old logs are never appended to. This is temporary: from M4, flushing to L0 replaces it.
- WAL tail classification: damage with no valid record after it is a torn write and recovery stops there cleanly. Damage followed by valid records is corruption: an error with `paranoid_checks`, otherwise point-in-time recovery stops at the damage.
- MSRV 1.89 (for `File::try_lock`). New dependencies: `crc32fast` (checksums), dev-only `tempfile`.

**Milestone 3 additions** (decided while planning M3):
- `FileSystem::open_random` returns a `RandomAccessFile` with `read_at(offset, len)` and `size()`. SSTables are read a block at a time, not whole. On unix it uses `pread`.
- Block entries use varints (LEB128) for lengths: `shared | non_shared | value_len | key delta | value`.
- The block trailer is only a 4-byte CRC32. There's no compression byte: compression is out of scope for now.
- The footer is a fixed 48 bytes: index handle, filter handle, format version 1, a CRC over the first 36 bytes, and the magic `strataT1`. The filter handle is reserved (must be zero) until M4 adds bloom filters. *(Superseded in M4: the footer is now version 2, 56 bytes, with `max_seqno`; see below.)*
- The index stores each block's full last key. LevelDB's shorter separator keys are explained but not implemented.
- No block cache yet. Every block read goes to the file.

**Milestone 4 additions** (decided while planning M4):
- `FileSystem::rename(from, to)` is atomic and, like create and remove, durable only after `sync_dir`.
- **File names** share one number space: logs are `{n:06}.log`, tables `{n:06}.sst`. A table is written as `{n:06}.sst.tmp`, then `finish` (which syncs it), `rename` to `{n:06}.sst`, `sync_dir`. Only then is it published to readers, and only then is the log it came from removed (followed by another `sync_dir`). Leftover `*.sst.tmp` files are deleted at open. A table is never written from an empty memtable.
- **Footer v2** is 56 bytes: `index handle (16) | filter handle (16) | max_seqno u64 | version u32 = 2 | crc32 over bytes 0..44 | magic strataT1`. `max_seqno` is the highest sequence number in the table, so open can restore the sequence counter after every log is gone. Version 1 files are rejected.
- **Bloom filter** over user keys (consecutive duplicates added once). Hash: `fmix64(fnv1a64(key))`. Probes by double hashing: `delta = (h >> 32) | 1`, bit `i` is `(h + i·delta) mod m_bits` in wrapping u64 arithmetic. `k = clamp(round(bits_per_key · ln 2), 1, 30)`. Block layout: `bit array (m = max(ceil(n · bits_per_key / 8), 8) bytes) | k u8`, with the usual CRC trailer. `bloom_bits_per_key = 0` writes no filter (handle `(0, 0)`).
- **Replay skip invariant:** every seqno ≤ `table_max` (the largest `max_seqno` of any table) is in some table, because a flush always writes the whole memtable, a memtable holds every seqno since the previous flush, and rotation happens only under the writer lock between batches. Replay therefore skips entries with seqno ≤ `table_max`. After open, `last_seqno = max(table_max, highest seqno replayed)`.
- **Read order:** load `visible_seqno` first, then the read state `{mem, imm, tables newest-first}`. `get` stops at the first `Found` or `Deleted`. `scan` merges all sources, newest wins per user key, and drops tombstones after merging.
- **Write-path flush trigger:** a write flushes first when the memtable is non-empty and its approximate size is ≥ `memtable_size`, before logging the batch. A failed flush poisons the writer and the batch is neither logged nor applied.
- **Table options are validated at open** (`block_size` 1..=1 GiB, `restart_interval` ≥ 1, `bloom_bits_per_key` ≤ 64), so a bad option can't first fail at a flush and poison a working database. File numbers above 2^48 in the directory are `Corruption`.
- **`SimFs::crash_reordered(seed)`**: a power loss that keeps an arbitrary subset of unsynced directory changes. POSIX doesn't order unsynced directory changes. Plain `crash()` treats `sync_dir` as an atomic snapshot, so it can't see a missing `sync_dir` between two directory changes. `sync_dir` also drops the contents of files that can no longer come back, so an in-memory `Db` doesn't keep deleted files.
- **Deviations in M4:**
  - **Flush runs on the writer's thread.** A write that triggers it waits for it. The background flush thread arrives in M8 with group commit.
  - **`scan` collects the results from every source into memory** before returning them. Streaming merging iterators are M6. *Resolved in M6: `scan` collects from the streaming `Db::iter`.*
  - **L0 grows without bound.** Every flush adds a table and reads check all of them. Compaction is M7. *Resolved in M7.*
  - **The directory listing is the source of truth for live tables** until the manifest in M5. It works for adding one file at a time. It can't express "replace these five files with these three" atomically, which compaction needs. That's the motivation for M5.
  - **The table footer grows from 48 to 56 bytes, and the format version goes from 1 to 2.** Chapter 03 said M4 wouldn't need a new format. That was true for the filter, but storing `max_seqno` does need one, and the chapter gets a correction.

**Milestone 5 additions** (decided while planning M5):
- **File names** share one number space: `{n:06}.log`, `{n:06}.sst`, `MANIFEST-{n:06}`. `CURRENT` holds exactly `MANIFEST-{n:06}\n`; `CURRENT.tmp` is `CURRENT` being replaced. `*.sst.tmp` is no longer written.
- **Manifest:** the WAL record format, one `VersionEdit` per record. Edit fields are tagged (varint32 tag, then its fields): 1 `log_number`, 2 `next_file_number`, 3 `last_sequence`, 4 new file (level, number, file_size, smallest, largest), 5 deleted file (level, number). Unknown tags, truncated fields, repeated tags 1–3, levels ≥ 7 and bad key ranges are `Corruption`.
- **Replaying a manifest:** a file added twice or deleted while absent, a counter never set, a number ≥ `next_file_number`, `last_sequence` above `MAX_SEQNO` (2^56 − 1), or `next_file_number` above 2^48 is `Corruption`. A torn tail is ignored; damage followed by valid records is always `Corruption`.
- **`CURRENT` is replaced** by writing and syncing `CURRENT.tmp`, syncing the directory (so everything the new manifest names is durable first), renaming, and syncing the directory again.
- **A new database** is a directory with no `CURRENT` and no `*.log` or `*.sst`. Its first open writes `MANIFEST-000001` and `CURRENT` before any log. No `CURRENT` but a log or table present is `Corruption("CURRENT is missing")`.
- **Open:** read `CURRENT` and its manifest; take `next_file_number` as the larger of the manifest's and the directory's highest number + 1; open every listed table (missing, wrong size, or `max_seqno > last_sequence` is `Corruption`); replay logs numbered ≥ `log_number` (an entry ≤ `last_sequence` is `Corruption`); flush the replay to a table; create a new log; write a new manifest holding one snapshot edit; replace `CURRENT` (the commit point); delete obsolete files.
- **Flush:** new log and directory sync; rotate; write the table (`{n}.sst`, finish, directory sync); append and sync the edit (the commit point); install the new version; delete obsolete files. Failures poison, including a failed manifest append.
- **Manifest damage vs torn tail:** the WAL reader only looks for valid records in later 32 KiB blocks, which a small manifest never has. Because a manifest is synced after every edit, any valid record start after damage, anywhere in the file, means the damage is real (`Corruption`). Damage to the very last edit still looks torn; if that edit had committed a flush, its old log is gone, and open catches it: **the log the manifest names as current must exist** (when `log_number > 0`).
- **Obsolete files** (deleted without a directory sync): logs below `log_number`, manifests other than the current one, `CURRENT.tmp`, and tables in neither the current version nor any version a reader still holds.
- **`SimFs`:** an unsynced rename over an existing file is undone by a crash (old contents restored); `crash_reordered` keeps or undoes such a rename as one change.
- **Deviations in M5:**
  - **Tables lose the `.sst.tmp`-then-rename step from M4.** The manifest edit is the commit point now, so a half-written table is an orphan, not a risk.
  - **M4's replay-skip invariant is replaced by `log_number`.**
  - **Milestone 4 directories are refused** ("CURRENT is missing"), with no migration.
  - **The manifest is rotated only at open.** Size-based rotation comes when compaction makes edits frequent (M7). *Resolved in M7: it also rotates by size.*
  - **`Version` has 7 levels but only L0 is used** until compaction (M7). Deleted-file edits and reference-counted deletion are built and tested now, but only tests exercise them until M7. *Resolved in M7.*
  - **Table files are opened once per open and kept open** (one descriptor per live table). A table cache with a size limit is out of scope.

**Milestone 6 additions** (decided while planning M6):
- **Internal cursors** share one crate-internal trait, `InternalIterator`: `valid`, `key` (an encoded internal key), `value`, `seek_to_first`, `seek(target)` (first entry `>=` target by `compare_encoded`) and `next` (a no-op when not valid). `seek*` and `next` return `Result`; after an `Err` the position is unspecified and callers stop. Implementations: `MemIter` (memtable), `TableIter<T: Deref<Target = Table>>` (one table), `LevelIter` (one level ≥ 1, one table open at a time) and `MergingIter` (a k-way merge with a binary min-heap of child indices; ties broken by child index).
- **Level invariant.** In every level ≥ 1, tables are sorted by `smallest` and don't overlap in internal-key order: `largest(i) < smallest(i+1)` by `compare_encoded`. The versions of one user key may span two adjacent tables. `ManifestState::apply` rejects an edit that breaks this with `Corruption`.
- **`Version::get(user_key, snapshot)`**, first `Found` or `Deleted` wins: L0 newest first, skipping a table when `user_key` is outside `[user(smallest), user(largest)]`; then each level `1..7` by binary search for the first table with `largest >= (user_key, snapshot, Put)` in internal-key order, asking only that table if `user_key >= user(smallest)`. Never search by user key alone: a straddling key would pick the earlier table and miss the later one.
- **`Db::iter(start, end)`** returns a `DbIter` (`Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>`) over user keys. It takes `visible_seqno`, then the read state, as `get` does, and holds that `Arc<ReadState>` for its whole life. For each user key in order, the first entry with `seqno <= snapshot` decides: a `Put` gives a row, a `Delete` gives none, and older entries are skipped. `Included(k)` seeks to `(k, MAX_SEQNO, Put)`; `Excluded(k)` seeks to `(k, 0, Delete)` and skips `k`; iteration stops at the first user key past `end`. A reversed or empty range yields nothing. Creating the iterator positions every source, so `Db::iter` itself can return an error; after that, an error is yielded once by `next`, then `None`; after `Db::close`, `Err(Closed)` once, then `None`. `DbIter` is `Send` and reports `entries_examined()` and `sources()`.
- **`Db::scan`** keeps its signature and collects `Db::iter`.
- **Deviations in M6:**
  - **Iteration is forward only.** No reverse scans.
  - **No public snapshots yet.** An iterator sees the snapshot taken when it was created; `Db::snapshot()` comes with M8.
  - **Level 1+ read paths run only in tests** until compaction (M7) creates those levels. *Resolved in M7.*
  - **The memtable cursor re-seeks under the read lock on every step** (O(log n) per `next`, plus a copy of the key and value). A lock-free skiplist iterator would avoid both.
  - **The public `TableIter` type becomes `TableIter<T>`.** `Table::iter` keeps working; `Table::iter_arc` returns a cursor that owns an `Arc<Table>`.

**Milestone 7 additions** (decided while planning M7):
- **Options.** `Options.compaction: CompactionOptions { auto (true), l0_trigger (4), level1_size (10 MiB), level_multiplier (10), table_target_size (2 MiB) }` and `Options.max_manifest_size` (4 MiB). Validated at open (`l0_trigger`, `level1_size`, `table_target_size` and `max_manifest_size` ≥ 1, `level_multiplier` ≥ 2), so a bad value is `InvalidArgument` before any write. Level `n ≥ 1` targets `level1_size · level_multiplier^(n−1)` bytes (saturating).
- **Scores.** L0: tables / `l0_trigger`. L1–L5: bytes / target. L6, the last level, is never a source. The highest score ≥ 1 is compacted; on a tie, the lower level.
- **Inputs.**
  - **From L0:** all L0 tables, so an older overlapping L0 table never stays above newer data that moved down.
  - **From level ≥ 1:** the first table whose `smallest` is after the level's pointer (wrapping), grown while a neighbour shares a boundary user key, so a key whose versions straddle two tables moves down whole. The pointer becomes the inputs' `largest`; pointers live in memory and start empty at open.
  - **Target level:** every table whose user-key range overlaps the sources' user-key range, inclusive, grown to neighbours that share a boundary user key (as the sources are). Internal-key overlap, or a target table taken without its straddling neighbour, would leave an older version of a boundary key behind, and a dropped tombstone could then uncover it.
  - **Trivial move:** one source table at level ≥ 1 with no target tables changes level with no rewrite.
- **Drop rule** (`smallest_snapshot` = the writer's `last_seqno` in M7). In internal-key order: an entry is dropped when an earlier entry for the same user key has `seqno ≤ smallest_snapshot`; a `Delete` with `seqno ≤ smallest_snapshot` is also dropped when no level deeper than the output level has a table whose user-key range holds the key. A dropped tombstone still counts as the earlier entry, so older versions behind it are dropped too.
- **Outputs** are cut when the current table's estimated size reaches `table_target_size` and the next entry's user key differs, so a user key never spans two outputs. If nothing survives, no table is written.
- **Commit order:** outputs finished (each synced); directory synced; one manifest edit deleting the inputs and adding the outputs, appended and synced (**the commit point**); the new version installed; obsolete files deleted (tables an older version a reader holds are kept).
- **Failure policy.** A failure before the commit point changes nothing: the database is not poisoned, outputs already written are removed best-effort, and the call that ran the compaction (a write that flushed, `Db::flush` or `Db::compact`) returns the error; a write that gets it was neither logged nor applied. A failure at or after the commit point poisons, as a failed flush does.
- **`read_view` loads the seqno and the state under one `state.read()` guard.** M4's argument ("entries only move from newer to older sources") no longer holds once compaction deletes shadowed versions: a reader could load snapshot 8, a writer could put `k@9`, flush, and compaction drop `k@5`, and the reader would then load a state with no version of `k` it may see. Under the guard no state is installed between the two loads, and compaction runs under the writer lock where `last_seqno == visible_seqno`, so a snapshot taken with the new state is ≥ every seqno compaction judged by.
- **When it runs.** After every successful flush (including `Db::flush`), while `auto` and some score is ≥ 1. Not at open or close. **`Db::compact()`** flushes, then compacts each non-empty level `n` below `max(1, deepest non-empty level)` whole into `n + 1`, leaving all data in one level. Everything rewritten loses its shadowed versions, and the last step drops tombstones; deepest-level tables nothing above overlaps aren't rewritten.
- **`Db::stats() -> Stats`**: tables and bytes per level, plus flush bytes, compaction bytes read and written, compactions and trivial moves since open.
- **Manifest rotation.** After an edit is appended, if the manifest is ≥ `max_manifest_size`: allocate a number, write a new manifest holding `state.snapshot()`, replace `CURRENT`, and switch to it; the old manifest becomes obsolete. A failure here poisons.
- **Deviations in M7:**
  - **Compaction runs inline, after each flush, on the flushing thread, with the writer lock held.** A write that triggers a flush also waits for the compactions it causes. The background thread arrives in M8 with the background flush and group commit.
  - **Compaction pointers aren't persisted.** They reset at open.
  - **No grandparent-overlap limit on output size.** Outputs are cut on size only.
  - **`smallest_snapshot` is the writer's `last_seqno`** until public snapshots (M8). Open iterators read their own version's tables, which compaction never changes.

## 6. Testing strategy

Correctness comes first, so these tests run from milestone 1:

- **Model test (oracle).** `proptest` generates random sequences of put, delete, get, scan, flush, reopen and snapshot. They run against strata and against a plain `BTreeMap`, and the results must match. The test is extended at every milestone.
- **Crash tests.** These run on `FaultyFs`: run random operations, "crash" at random points, reopen, and check two things:
  - every write acknowledged under `SyncPolicy::Always` is present
  - nothing appears that was never written
- **Fault injection.** Failed syncs, I/O errors and corrupted bytes must produce an error, never wrong data.
- **Format unit tests** for blocks, bloom filter, WAL records and the manifest.
- **Concurrency tests.** Many writer and reader threads, checked against the model.

## 7. Benchmarks

- `criterion` micro-benchmarks for block search, bloom lookup and memtable insert.
- A `strata-bench` binary for workloads:
  - fill sequential / random
  - read random (warm and cold)
  - scan
  - durable writes at 1, 4 and 16 writers (shows the group-commit effect)
- Report p50/p99 latency and ops/s, with hardware, OS, file system, sync policy and dataset size listed.
- Optional `--features bench-rocksdb` runs the same workloads on RocksDB, with the configuration printed in full.
- **No target numbers are set in advance.** We report what this machine actually does.

## 8. Milestones (each ends at a stop point)

| # | Milestone | Learning chapter covers |
|---|---|---|
| 0 | Repo scaffold, API skeleton, error type, CI | Why LSM; LSM vs B-tree vs Bitcask; project tour |
| 1 | Internal key encoding + memtable + in-memory DB + model test | Sequence numbers, tombstones, key ordering, why `BTreeMap` first |
| 2 | `FileSystem` trait + WAL + recovery from WAL | Write-ahead logging, fsync semantics (incl. macOS), CRCs, torn writes |
| 3 | SSTable writer/reader: blocks, index, footer, checksums | Block layout, prefix compression, restart points, immutability |
| 4 | Bloom filters + flush memtable → L0 | Bloom math, false positive rate, flush lifecycle |
| 5 | Version set + manifest + `CURRENT` | Metadata atomicity, atomic rename, reference counting files |
| 6 | Merging iterators, multi-level reads, range scans | k-way merge, iterator design, read amplification |
| 7 | Leveled compaction (background) | Write/space/read amplification, leveled vs tiered, tombstone dropping |
| 8 | Snapshots + concurrency + group commit | MVCC, lock design, group commit, memory ordering basics |
| 9 | Crash and fault-injection test suite (`FaultyFs`) | Testing for durability, how FoundationDB/TigerBeetle test |
| 10 | Benchmarks + optional RocksDB comparison + tuning | Benchmark honesty, profiling, where the time goes |
| 11 | Polish: README, architecture doc, final interview guide | Telling the project's story in an interview |

Deviation from what I first sketched to you: the **version set / manifest** is now its own milestone (5), and the **storage trait** arrives with the WAL (2). Both are foundations that later stages need.

## 9. Repo layout (planned)

```
strata/
  src/  lib.rs  db.rs  key.rs  memtable.rs  wal/  sstable/  bloom.rs
        version/  compaction.rs  iter.rs  fs/ (os.rs, faulty.rs)  error.rs
  tests/      model.rs  crash.rs  concurrency.rs
  benches/    criterion micro-benchmarks
  src/bin/strata-bench.rs
  docs/learn/ 00-why-lsm.md … 11-story.md
  docs/interview/ questions per chapter
  docs/specs/ this design
  README.md  ARCHITECTURE.md  BENCHMARKS.md
```

## 10. Calls I made (please check)

- Start the memtable with `BTreeMap` + lock; consider a skiplist later.
- 32 KB WAL blocks and 4 KB SSTable blocks, about 10 bits/key bloom filter (LevelDB defaults, well documented).
- Single crate, not a workspace. Simpler; we can split later.
- MIT or Apache-2.0 dual licence (standard for Rust).
- GitHub Actions CI running `cargo test`, `clippy` and `fmt` on Linux and macOS.

## 11. Left to the builder

Exact function signatures, module boundaries inside each milestone, option defaults beyond the ones above, and benchmark dataset sizes. Each is decided in the implementation plan and explained in the chapter.
