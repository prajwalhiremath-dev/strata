# strata Milestone 6: Merging iterators, multi-level reads, streaming scans. Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace `scan`'s collect-everything-then-merge (an M4 deviation) with a **streaming iterator**. A public `Db::iter(start, end)` walks every source together in sorted order through a k-way **merging iterator**, sees one consistent snapshot taken when it was created, and holds only one entry per source in memory. Point lookups and iterators also learn to read **levels 1 and deeper**, where tables don't overlap, so one binary search picks the single table to look in. Compaction (M7) will create those levels; this milestone makes the read path ready for them and tests it on hand-built versions.

**Architecture:**

- **One cursor trait** (`InternalIterator`) over encoded internal keys: `valid`, `key`, `value`, `seek_to_first`, `seek`, `next`. Moving can fail, so `seek*` and `next` return `Result`. It has four implementations:
  - **`MemIter`:** a memtable cursor that remembers its current key and, on each step, takes the memtable's read lock just long enough to find the next key. A long scan never blocks writers.
  - **`TableIter`:** the existing two-level table cursor, now generic over how it holds its table, so a scan can own an `Arc<Table>`.
  - **`LevelIter`:** walks one level ≥ 1 by opening a cursor on one table at a time, in key order.
  - **`MergingIter`:** k-way merge of any children by `compare_encoded`, using a hand-rolled binary min-heap of child indices.
- **`DbIter`** (public) owns the `Arc<ReadState>` it was built from (so its version's tables stay alive, M5) and a snapshot seqno. It turns the merged stream of internal entries into user rows: skip versions newer than the snapshot, keep the newest visible version per user key, hide tombstones, and stop at the end bound. It implements `Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>`. After an error it yields that error once, then `None`.
- **`Version::get`** searches L0 newest first, skipping tables whose user-key range can't hold the key. Then each deeper level by binary search: the first table whose `largest` is `≥` the lookup key `(user_key, snapshot, Put)` in internal-key order is the only candidate.

**Tech Stack:** Rust ≥ 1.89, `crc32fast` 1, `parking_lot` 0.12. Dev: `proptest` 1, `tempfile` 3. No new dependencies.

**Spec:** `docs/specs/2026-11-18-lsm-engine-design.md` (Public API "range `scan` (iterator)"; milestone 6). Task 1 amends it.

## Global Constraints

- **The trait** (crate-internal, in `src/iter.rs`):
  ```rust
  pub(crate) trait InternalIterator: Send {
      fn valid(&self) -> bool;
      fn key(&self) -> &[u8];          // encoded internal key; only when valid()
      fn value(&self) -> &[u8];        // only when valid()
      fn seek_to_first(&mut self) -> Result<()>;
      fn seek(&mut self, target: &[u8]) -> Result<()>;  // first entry >= target (compare_encoded)
      fn next(&mut self) -> Result<()>;                  // no-op when !valid()
  }
  ```
  After a method returns `Err`, the cursor's position is unspecified. Callers stop using it.
- **Level invariant.** In every level `≥ 1`, tables are sorted by `smallest` and **don't overlap in internal-key order**: `largest(i) < smallest(i+1)` by `compare_encoded`. The versions of one user key may span two adjacent tables. `ManifestState::apply` rejects an edit that would break this with `Corruption`, so replay fails, and `log_and_apply` refuses the edit before anything is logged.
- **`Version::get(user_key, snapshot)` order** (first `Found` or `Deleted` wins; `NotFound` continues):
  1. **L0**, newest first (highest number first). Skip a table when `user_key` is outside `[user(smallest), user(largest)]` (bytewise).
  2. **Each level `1..NUM_LEVELS`.**
     - Binary-search for the first table with `compare_encoded(largest, lookup) != Less`, where `lookup = (user_key, snapshot.min(MAX_SEQNO), Put)`.
     - If there is none, or `user_key < user(smallest)` of that table, the level has nothing; go on.
     - Otherwise ask only that table.

  Never search by user key alone: a user key straddling two tables would pick the earlier table, find nothing, and miss the versions in the later one.
- **`DbIter` rules:**
  - **Snapshot and state:** built from `read_view()`, which loads the seqno first, then the state (chapter 04 §3.10).
  - **Bounds:** `start`/`end` are `Bound<&[u8]>` over **user keys**, copied into the iterator.
  - **Positioning:**
    - `Included(k)` seeks to `(k, MAX_SEQNO, Put)`;
    - `Excluded(k)` seeks to `(k, 0, Delete)`, then skips entries whose user key equals `k`;
    - `Unbounded` uses `seek_to_first`.
  - **Rows:** for each user key in order, the first entry with `seqno ≤ snapshot` decides. A `Put` gives a row, a `Delete` gives none. All later entries for that key are skipped. The iteration stops at the first user key past `end`.
  - **A reversed or empty range** yields nothing.
  - **After `Db::close`,** `next` yields `Some(Err(Error::Closed))` once, then `None`.
  - `DbIter: Send`.
  - **Two counters, for the chapter:** `pub fn entries_examined(&self) -> u64` (internal entries the merge produced) and `pub fn sources(&self) -> usize` (child cursors merged).
- **`Db::scan`** keeps its signature and becomes `self.iter(start, end)?.collect()`.
- **`MemIter`:**
  - It holds an `Arc<Memtable>` and copies of the current key and value.
  - `next` takes the read lock and finds the first entry `> current key`, then releases the lock.
  - Entries inserted during iteration may appear; `DbIter`'s snapshot filters out anything newer.
- **`TableIter`** becomes `TableIter<T: Deref<Target = Table>>`:
  - `Table::iter(&self) -> TableIter<&Table>` is unchanged for existing callers.
  - `Table::iter_arc(self: &Arc<Table>) -> TableIter<Arc<Table>>`.
  - `TableFile.table` becomes `Arc<Table>`.
- **`LevelIter`:**
  - It walks the level's tables in order, with at most one `TableIter` open at a time.
  - `seek(t)` positions on the first table whose `largest ≥ t`.
  - When a table is exhausted, it moves on to the next table's first entry.
- **`MergingIter`:**
  - The current child is the one with the smallest key. Ties can't happen between sources (seqnos are unique); break them by child index anyway.
  - A hand-rolled min-heap of child indices, re-sifted after the top child moves.
  - `seek` and `seek_to_first` reposition every child and rebuild the heap.
- **`Memtable::scan` and `Table::scan`** lose their production callers. Keep both as `#[cfg(test)]` oracles: `table_matches_memtable` compares them.
- Carried over:
  - `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` (clippy ≥ 1.100) and `cargo test --all-targets` pass before every commit, chained with `&&`.
  - Decoders and cursors never panic on bad data.
  - Internal-key comparisons use `compare_encoded`.
  - No time estimates. No co-author trailer.
  - The standard chapter and interview formats.

## Review Focus

1. **A user key whose versions straddle two L1 tables,** for `get` at several snapshots and for `seek`/iteration. Pinned in Task 3.
2. **Snapshot stability:** an iterator created before an overwrite, a delete, an insert and a flush returns exactly the rows that existed at creation. The overwrite case catches a newer invisible version hiding the visible one. Pinned in Task 4.
3. **The multi-level model:** random histories split by age into L2, L1, L0, `imm` and `mem`, with L1+ cut at arbitrary points. `get` and the iterator must match a `BTreeMap` at random snapshots. Pinned in Task 4.
4. **A fault mid-scan:** a corrupted data block gives the rows before it, one `Err`, then `None`, and `scan` returns the error. Pinned in Task 4.
5. **The merge itself:** a proptest of random sorted children with interleaved `seek`s and `next`s against a sorted union, including empty children and many children. Pinned in Task 2.

## Deviations from the spec (tell the user; recorded in Task 1)

- **Iteration is forward only.** No `prev` or reverse scans. LevelDB has them; nothing in strata's plan needs them yet.
- **No public snapshots yet.** An iterator sees the snapshot taken when it was created; `Db::snapshot()` comes with M8.
- **Level 1+ read paths run only in tests until compaction (M7) creates those levels.** They're pinned by the multi-level model test on hand-built versions.
- **The memtable cursor re-seeks under the read lock on every step** (O(log n) per `next`, plus a copy of the key and value). A lock-free skiplist iterator would avoid both; that's a possible later change to the memtable (chapter 01).
- **The public `TableIter` type changes** to `TableIter<T>`. `scan` still returns a `Vec`, now built from the iterator.

## Not in this milestone

Compaction, reverse iteration, public snapshots, a block cache, prefix seeks, iterator bounds pushed into tables.

---

### Task 1: The `InternalIterator` trait, `MemIter`, owned `TableIter`; spec amendment

**Files:**
- Create: `src/iter.rs` (the trait, module docs), `src/iter/mem.rs` (`MemIter`). Use `src/iter/mod.rs` if the module grows.
- Modify: `src/lib.rs`, `src/memtable.rs`, `src/sstable/table.rs`, `src/version/set.rs` (`TableFile.table: Arc<Table>`), `src/db/recovery.rs`, `src/db/flush.rs`, `docs/specs/2026-11-18-lsm-engine-design.md`

**Interfaces:**
- Produces:
  ```rust
  // iter
  pub(crate) trait InternalIterator: Send { /* as Global Constraints */ }
  pub(crate) struct MemIter { /* Arc<Memtable>, current key + value */ }
  impl MemIter { pub(crate) fn new(mem: Arc<Memtable>) -> MemIter; }   // starts not valid
  // sstable
  pub struct TableIter<T: Deref<Target = Table>> { .. }
  impl Table { pub fn iter(&self) -> TableIter<&Table>; pub fn iter_arc(self: &Arc<Table>) -> TableIter<Arc<Table>>; }
  impl<T: Deref<Target = Table> + Send> InternalIterator for TableIter<T>
  ```
  `MemIter` needs a memtable method that finds the first entry after a key, for example `Memtable::first_at_or_after(&self, Bound<&InternalKey>) -> Option<(InternalKey, Vec<u8>)>`.

- [ ] **Step 1: Write the failing tests.**
  - In `iter/mem.rs`:
    - **`mem_iter_matches_entries`** (proptest): after random inserts, a full walk equals `entries()` encoded.
    - **`mem_iter_seek`**: before, between and after keys, plus an exact hit, all in internal-key order. For example, `seek(k@6)` among `k@9, k@5, k@1` lands on `k@5`.
    - **`inserts_during_iteration_do_not_break_it`**:
      1. Insert `a, c, e`, then walk to `c`.
      2. Insert `b` and `d`.
      3. `next` gives `d`, then `e`. `b` sorts before the cursor, so it's never seen.
    - **`empty`**.
  - In `table.rs`:
    - **`arc_iter_outlives_borrow`**: an `iter_arc` cursor still works after the original `Arc` is dropped.
    - Existing table tests keep passing through `iter()`.
  - In `iter.rs`: **`iterators_are_send`**, a compile-time check (`fn assert_send<T: Send>()`) for `MemIter` and `TableIter<Arc<Table>>`.
- [ ] **Step 2: Run them.** Run `cargo test --lib iter:: sstable::`. Expected: compile failure.
- [ ] **Step 3: Implement.**
  - **`TableIter<T>`:** the existing cursor with `table: T`.
  - **`TableFile.table`:** `Arc<Table>`; update its constructors in recovery, flush and the version tests.
  - **`Memtable::scan` and `Table::scan`:** leave them alone here. Task 4 removes their last production caller and marks them `#[cfg(test)]`.
- [ ] **Step 4: Run the tests.** Run `cargo test --all-targets`. Expected: PASS.
- [ ] **Step 5: Amend the spec.** Add a "Milestone 6 additions" section: the trait, the level invariant, the `Version::get` order, the `DbIter` rules, and the deviations above, verbatim. Mark the M4 deviation "`scan` collects … Streaming merging iterators are M6" as resolved in M6.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(iter): internal cursor trait, memtable cursor, owned table cursor"
  ```

---

### Task 2: `MergingIter`

**Files:**
- Create: `src/iter/merge.rs`

**Interfaces:**
- Produces:
  ```rust
  pub(crate) struct MergingIter { children: Vec<Box<dyn InternalIterator>>, heap: Vec<usize>, entries: u64 }
  impl MergingIter {
      pub(crate) fn new(children: Vec<Box<dyn InternalIterator>>) -> MergingIter;  // starts not valid
      pub(crate) fn entries_examined(&self) -> u64;   // positions produced (each valid key after seek*/next)
      pub(crate) fn len(&self) -> usize;              // number of children
  }
  impl InternalIterator for MergingIter
  ```
  Tests need a `VecIter` test helper: a cursor over a sorted `Vec<(Vec<u8>, Vec<u8>)>`, which can be told to fail on the n-th move.

- [ ] **Step 1: Write the failing tests** in `merge.rs`:
  - **`merge_matches_sorted_union`** (proptest):
    - Inputs: 0–8 children, each 0–30 distinct internal keys, with no key repeated across children.
    - Moves: random interleaved `seek(random key)`, `seek_to_first` and `next` ops.
    - After every op, the position must equal a lower-bound search over the sorted union.
  - **`no_children` and `all_children_empty`**: never valid.
  - **`many_children`**: 200 children of one key each come out sorted.
  - **`child_error_propagates`**: the failing helper's error comes back from `next`, and from `seek`.
  - **`entries_examined_counts_positions`**.
- [ ] **Step 2: Run them.** Run `cargo test --lib iter::merge`. Expected: compile failure.
- [ ] **Step 3: Implement** the heap: `sift_down` on the top after `next`, a full rebuild after `seek*`, and invalid children removed from the heap.
- [ ] **Step 4: Run the tests.** Expected: PASS.
- [ ] **Step 5: Mutation check.** Compare children bytewise (`a < b`) instead of with `compare_encoded`. Expected: `merge_matches_sorted_union` fails, because a key's newer version sorts after its older one bytewise. Revert and record it in the ledger.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(iter): k-way merging iterator"
  ```

---

### Task 3: Levels ≥ 1: invariant, `Version::get`, `LevelIter`

**Files:**
- Create: `src/iter/level.rs`
- Modify: `src/version/state.rs`, `src/version/set.rs`

**Interfaces:**
- Produces:
  ```rust
  // state.rs: ManifestState::apply also rejects overlapping L1+ tables (Corruption)
  // set.rs
  impl Version {
      pub(crate) fn get(&self, user_key: &[u8], snapshot: SeqNo) -> Result<Lookup>;
      /// One cursor per L0 table (newest first), then one LevelIter per non-empty deeper level.
      pub(crate) fn iterators(&self) -> Vec<Box<dyn InternalIterator>>;
  }
  // level.rs
  pub(crate) struct LevelIter { files: Vec<Arc<TableFile>>, index: usize, current: Option<TableIter<Arc<Table>>> }
  impl LevelIter { pub(crate) fn new(files: Vec<Arc<TableFile>>) -> LevelIter; }
  impl InternalIterator for LevelIter
  ```

- [ ] **Step 1: Write the failing tests.** Use a test helper that builds a `Version` on `SimFs` from per-level lists of tables. Each table is built from given entries.
  - In `state.rs`:
    - **`rejects_overlapping_l1`**: an edit adding an L1 table overlapping an existing one is `Corruption`, and the state is unchanged.
    - **`allows_adjacent_l1_and_any_l0`**: `largest < next smallest` is fine, and overlapping L0 tables are fine.
    - **`straddling_user_key_is_allowed`**: L1 table A ends at `k@7` and table B starts at `k@5`. That's not an overlap in internal-key order.
  - In `set.rs`:
    - **`get_l0_range_skip`**: a key outside an L0 table's user-key range doesn't read its data blocks (`data_block_reads` unchanged).
    - **`get_l1_binary_search`**: 10 L1 tables. A key in table 6 reads only table 6. A key between two tables reads none.
    - **`get_straddling_key`**: L1 A = `[a@3, k@9, k@7]`, B = `[k@5, k@2, z@1]`. Then `get(k, 8)` = the `k@7` value; `get(k, 6)` = the `k@5` value (in B); `get(k, 1)` = `NotFound`. Repeat with `k@5` as a tombstone, giving `Deleted`.
    - **`get_level_order`**: the same key in L0, L1 and L2, where the newest (L0) wins; delete it in L0 and L1's older value stays hidden.
  - In `level.rs`:
    - **`level_iter_walks_all_files`**: 5 tables come back in order.
    - **`level_iter_seek`**: before the first table, inside one, between two (lands at the next table's first entry), after the last (invalid), and onto the straddling key's versions in B.
    - **`level_iter_opens_one_table_at_a_time`**: after `seek` into table 3, tables 1 and 2 have `data_block_reads == 0`.
- [ ] **Step 2: Run them.** Run `cargo test --lib version:: iter::level`. Expected: compile failure.
- [ ] **Step 3: Implement** per Global Constraints.
- [ ] **Step 4: Run the tests.** Expected: PASS.
- [ ] **Step 5: Mutation checks.** Revert each and record it:
  - (a) L1 binary search by user key: pick the first table with `user(largest) ≥ user_key`. Expected: `get_straddling_key` fails.
  - (b) Drop the overlap check. Expected: `rejects_overlapping_l1` fails.
  - (c) Skip the L0 range check. Expected: `get_l0_range_skip` fails.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(version): reads across levels; L1+ tables must not overlap"
  ```

---

### Task 4: `DbIter`, `Db::iter`, and the read path through versions

**Files:**
- Create: `src/iter/db.rs`
- Modify: `src/db/mod.rs` (`get` through `Version::get`; `iter`; `scan` on `iter`), `src/lib.rs` (`pub use iter::DbIter`), `src/memtable.rs` / `src/sstable/table.rs` (`#[cfg(test)]` on the old `scan`s), `tests/model.rs`
- Create: `tests/iter.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct DbIter { /* inner: MergingIter, state: Arc<ReadState>, snapshot, bounds, closed: Arc<AtomicBool>, fused flag */ }
  impl DbIter {
      /// `closed` is the database's closed flag (`DbInner.closed` becomes `Arc<AtomicBool>`);
      /// a test that builds a `ReadState` by hand passes a fresh one.
      pub(crate) fn new(state: Arc<ReadState>, snapshot: SeqNo, start: Bound<&[u8]>, end: Bound<&[u8]>, closed: Arc<AtomicBool>) -> Result<DbIter>;
      pub fn entries_examined(&self) -> u64;
      pub fn sources(&self) -> usize;
  }
  impl Iterator for DbIter { type Item = Result<(Vec<u8>, Vec<u8>)>; }
  impl Db { pub fn iter(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<DbIter>; }
  ```
  `DbIter::new` taking any `ReadState` is what lets the model test feed it hand-built multi-level versions.

- [ ] **Step 1: Write the failing tests.**
  - In `tests/iter.rs` (public API, `SimFs`):
    - **`iter_matches_scan_semantics`**: bounds (`Included`, `Excluded`, `Unbounded`, reversed, empty), tombstones hidden, the newest value only.
    - **`snapshot_is_fixed_at_creation`**:
      1. Put `a=1`, `b=1`, `c=1`, then create the iterator.
      2. Overwrite `a=2`, delete `b`, insert `bb=1`, `flush()`, and put `d=1`.
      3. Drain: exactly `a=1, b=1, c=1`.
    - **`iterator_survives_many_flushes`**: a 64 KiB memtable, an iterator over 1,000 pre-written keys, and 20,000 more writes between `next` calls. It still yields exactly those 1,000.
    - **`iter_after_close_errors_once`**: `next` gives `Some(Err(Closed))`, then `None`.
    - **`fault_mid_scan`**:
      1. Write 5,000 keys, flush, reopen.
      2. `corrupt_byte` inside a middle data block of the only table.
      3. The iterator yields a non-empty prefix of rows, then one `Err(Corruption)`, then `None`.
      4. `scan` returns `Err`.
    - **`streaming_counters`**: `sources()` equals mem + tables, and `entries_examined()` grows with overwritten versions.
    - **`db_iter_is_send`**: a compile-time check.
  - In `src/iter/db.rs` (unit, crate-internal): **`multi_level_model`** (proptest).
    1. Generate 0–200 random puts and deletes over keys from `a..=e` (1–3 bytes).
    2. Split the history by age into L2, L1, L0 (1–3 tables), `imm` and `mem`.
    3. Cut each L1+ run into tables at random points, keeping the level invariant. Build the `ReadState` through `Version::apply`.
    4. For random snapshots, check that `Version::get` plus the memtables (via a `get` helper using the same order as `Db::get`) and `DbIter` both equal a `BTreeMap` model of the history up to that snapshot.
  - In `tests/model.rs`: add **`Op::IterStart`** and **`Op::IterDrain`**, with weights 1 and 1.
    - `IterStart` keeps an open iterator and a clone of the model.
    - Later writes and flushes apply as usual.
    - `IterDrain` compares the iterator's rows to the model clone from its start.
    - `Reopen` and `Crash` drop any open iterator, because `SimFs` kills its handles.
- [ ] **Step 2: Run them.** Run `cargo test --test iter --test model --lib iter::db`. Expected: compile failure.
- [ ] **Step 3: Implement.**
  - `DbIter` per Global Constraints, with its children: `MemIter(mem)`, `MemIter(imm)`, and `version.iterators()`.
  - `Db::get`: memtables, then `state.version.get`.
  - `Db::scan` becomes `iter().collect()`.
  - `#[cfg(test)]` the old `scan` methods. Delete `Db::scan`'s merge code.
  - Time the model test before and after, and record both in the ledger.
- [ ] **Step 4: Run the tests.** Run `cargo test --all-targets`. Expected: PASS.
- [ ] **Step 5: Mutation checks.** Revert each and record it:
  - (a) `DbIter` emits the first entry per user key regardless of snapshot, then skips the rest. Expected: `snapshot_is_fixed_at_creation` fails (the `a=2` overwrite hides `a=1`).
  - (b) `DbIter` hides tombstones before deduplicating, so it falls through to an older `Put`. Expected: `iter_matches_scan_semantics` and `multi_level_model` fail.
  - (c) `read_view` loads the state before the seqno. Expected: none can be made to fail deterministically. Record that, as chapter 04 did, and keep the comment's argument.
  - (d) `DbIter` ignores the error from `next` and stops cleanly. Expected: `fault_mid_scan` fails.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(db): streaming iterator over a fixed snapshot; scan streams"
  ```

---

### Task 5: Experiment, chapter 06, interview notes, README, older chapters

**Files:**
- Create: `examples/scan_demo.rs`, `docs/learn/06-iterators.md`, `docs/interview/06-iterators.md`
- Modify: `README.md` (status, command, "Next"), `docs/learn/01-keys-and-memtable.md` (the `scan` row), `docs/learn/04-bloom-and-flush.md` (§3.10 `scan` merge, deviations table: "fixed in M6" done), `docs/learn/05-manifest-and-versions.md` (if anything it states about reads changed)

- [ ] **Step 1: Write `examples/scan_demo.rs`.**
  - **Part 1: read amplification in a scan.**
    1. 100,000 keys, each overwritten 0, 2 and 5 times across flushes, with a 1 MiB memtable.
    2. For each case, scan everything.
    3. Print the tables, `sources()`, rows returned, `entries_examined()`, entries per row, and the time.
  - **Part 2: tombstones.** Delete every other key, then scan, and print entries examined per row returned.
  - **Part 3: streaming.** Time to the first row from `iter()` against the time for a full `scan()` collect, at 100,000 keys.
  - Run: `cargo run --release --example scan_demo`. Expected:
    - entries per row grows with overwrites and tombstones (compaction, M7, brings it back down);
    - the first row arrives orders of magnitude sooner than the full collect.
- [ ] **Step 2: Write chapter 06.** Use the standard sections. Cover:
  - cursors versus Rust `Iterator`s, and why internal cursors return `Result`;
  - the k-way merge with a heap, its cost (`O(log k)` per entry), and why a linear scan over children was rejected;
  - from internal entries to user rows: the snapshot filter, dedup by user key, and tombstones;
  - snapshot stability, and what the iterator holds (`Arc<ReadState>` → version → tables, so M5's reference-held deletion now protects real readers);
  - the memtable cursor's re-seek design and its cost;
  - levels ≥ 1: the non-overlap invariant, binary search in internal-key order, and the straddling key;
  - the L0 range skip;
  - read amplification, with the experiment's real numbers, and why compaction is next;
  - fault handling mid-scan;
  - the deviations table, each with the milestone that addresses it.
- [ ] **Step 3: Write the interview notes.** 8 Q&As in the established format. Topics:
  - designing an LSM iterator stack
  - the k-way merge and its complexity
  - making iterators see a consistent snapshot
  - why deleted data still costs scan time
  - point lookups across L0 and deeper levels
  - the straddling-key bug
  - iterating while writes and flushes continue
  - read amplification and what reduces it
- [ ] **Step 4: Update `README.md` and the older chapters' notes** listed above.
- [ ] **Step 5: Commit and push.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "docs: chapter 06 iterators, scan experiment" && git push
  ```
  Expected: CI is green on ubuntu-latest, macos-latest and msrv 1.89.
- [ ] **Step 6: Stop.** Ask the user for questions on chapter 06 before planning milestone 7.
