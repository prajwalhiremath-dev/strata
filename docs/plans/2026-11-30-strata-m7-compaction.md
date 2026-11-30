# strata Milestone 7: Leveled compaction. Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stop L0 from growing without bound (an M4 deviation). **Leveled compaction** merges tables down into levels 1–6, where each level is one sorted, non-overlapping run about 10× larger than the one above. While merging, it drops versions no reader can see and tombstones with nothing older left below them. Point lookups then check at most "L0 + one table per level". Scans stop wading through dead entries (chapter 06's experiment: 6 entries examined per row with five overwrites). The cost is **write amplification**: the same bytes are rewritten once per level they pass through, and this milestone measures how much.

**Architecture:**

- **When it runs.**
  - Compaction runs **inline**, right after every flush, on the thread that flushed, with the writer lock held.
  - It loops while any level's **score** is ≥ 1.
  - `Db::compact()` compacts everything into one level on demand.
  - The background thread comes in M8, together with the background flush and group commit (see Deviations).
- **Picking (`src/compaction/pick.rs`).** Score each level, take the highest score ≥ 1, and choose inputs:
  - **L0 → L1:** all L0 tables, plus every L1 table whose user-key range overlaps theirs.
  - **Ln → Ln+1:** one Ln table, chosen round-robin by a per-level pointer, expanded to any neighbour that shares a boundary user key; plus every Ln+1 table that overlaps by user key.
  - **A trivial move:** one source table with no overlap below just changes level, with no rewrite.
- **Merging (`src/compaction/run.rs`).**
  1. A `MergingIter` (M6) streams the inputs in internal-key order.
  2. A **drop rule**, parametrised on the smallest snapshot any reader may still use, decides each entry.
  3. Survivors are written to new tables, cut at about `table_target_size`, and only between user keys.
- **Committing.** The same steps as a flush (M5):
  1. outputs synced;
  2. directory synced;
  3. one manifest edit, "delete inputs, add outputs", appended and synced (**the commit point**);
  4. the new version installed;
  5. obsolete files deleted, except those an older version a reader holds still names.
- **Reads take their snapshot and their state together.** Compaction deletes versions, which breaks chapter 04's argument for `read_view` (see Global Constraints).
- **The manifest rotates by size** (M5 promised this for M7).

**Tech Stack:** Rust ≥ 1.89, `crc32fast` 1, `parking_lot` 0.12. Dev: `proptest` 1, `tempfile` 3. No new dependencies.

**Spec:** `docs/specs/2026-11-18-lsm-engine-design.md` ("Compaction (leveled)", milestone 7). Task 1 amends it.

## Global Constraints

- **Options** (in `src/options.rs`; validated at open with `InvalidArgument`, like table options):
  ```rust
  pub struct CompactionOptions {
      pub auto: bool,              // run after flushes; default true. Db::compact() works either way.
      pub l0_trigger: usize,       // L0 score = tables / l0_trigger; default 4; >= 1
      pub level1_size: u64,        // L1 target bytes; default 10 MiB; >= 1
      pub level_multiplier: u64,   // Ln target = level1_size * multiplier^(n-1); default 10; >= 2
      pub table_target_size: u64,  // cut outputs at about this size; default 2 MiB; >= 1
  }
  // Options gains `compaction: CompactionOptions` and
  // `max_manifest_size: u64` (default 4 MiB; >= 1).
  ```
  Level targets use saturating arithmetic.
- **Scores.**
  - L0: `tables / l0_trigger`.
  - L1–L5: `bytes / target(n)`.
  - L6, the last level, is never a source.
  - Pick the highest score ≥ 1.0; on a tie, the lower level.
- **Inputs** (`Compaction { level, inputs: [Vec<Arc<TableFile>>; 2], trivial_move: bool }`; `inputs[0]` is at `level`, `inputs[1]` at `level + 1`):
  - **Source level 0:** all of L0. Taking every L0 table is what guarantees an older overlapping L0 table never stays behind above newer data that moved down.
  - **Source level ≥ 1:**
    - Start with the first table whose `smallest` is after the level's pointer (`compare_encoded`), wrapping to the first table.
    - **Expand** while a neighbour shares a boundary user key: a previous table whose `user(largest)` equals the inputs' `user(smallest)`, or a next table whose `user(smallest)` equals their `user(largest)`.
    - Without this, a key whose versions straddle two tables would leave its older versions above its newer ones, and `Version::get` would return stale data.
    - After the compaction, the pointer becomes the inputs' `largest`. Pointers live in memory and start empty at open.
  - **Target level:** every table whose `[user(smallest), user(largest)]` overlaps the sources' user-key range, **inclusive, by user key**. Internal-key overlap would miss an older version of a boundary key, and the drop rule could then remove a tombstone that still hides it.
  - **Trivial move:** exactly one source table, no target tables, and source level ≥ 1. The edit deletes the file from `level` and adds the same `FileMeta` at `level + 1`, and `added` carries the existing `Arc<TableFile>`.
- **Drop rule** (`smallest_snapshot`: in M7, the writer's `last_seqno`). Walk entries in internal-key order, tracking the last user key seen and the seqno of the last entry kept or dropped for it.
  - **Shadowed version.** An entry is dropped when an earlier entry for the same user key has `seqno ≤ smallest_snapshot`: every reader sees that earlier entry instead.
  - **Tombstone.** A `Delete` with `seqno ≤ smallest_snapshot` is dropped when no level deeper than the output level has a table whose user-key range contains its key ("base level for the key").
  - **A dropped tombstone still counts** as "an earlier entry" for the shadow rule. Otherwise an older `Put` behind it would come back to life.
- **Outputs.**
  - Start a new output table when the current one's `TableBuilder::estimated_size()` is ≥ `table_target_size` **and** the next entry's user key differs from the last one added. A user key never straddles two outputs.
  - If nothing survives, the compaction writes no table and its edit only deletes inputs.
  - Outputs use `options.table`, bloom filter included.
- **Commit.** In order:
  1. outputs finished (each `finish` syncs);
  2. `sync_dir`;
  3. `log_and_apply({ deleted: inputs, new_files: outputs, next_file_number })`. **This is the commit point.**
  4. the new version joins a new `ReadState`, with `mem` and `imm` unchanged;
  5. `delete_obsolete_files`.
- **Failure policy.**
  - **Before step 3**, nothing changed. The database is **not** poisoned:
    - outputs already written are removed best-effort;
    - the error is returned by the call that ran the compaction (the write that triggered the flush, `Db::flush` or `Db::compact`);
    - a write that gets it was neither logged nor applied, as with a failed flush in M4.
  - **At or after step 3**, poison, as a flush does.
  - A corrupt input table therefore surfaces `Corruption` at each later compaction that reads it, and never makes the database unwritable.
- **`read_view` takes the seqno and the state under one `state.read()` guard.**
  - Chapter 04 argued that the seqno must come first because "entries only move from newer to older sources". Compaction breaks that: it *deletes* versions.
  - The failure without the guard:
    1. A reader loads snapshot 8.
    2. A writer puts `k@9`, flushes, and compaction drops the shadowed `k@5`.
    3. The reader then loads the new state and finds nothing for `k`.
  - With the guard, no state can be installed between the two loads. Compaction runs under the writer lock, where `last_seqno == visible_seqno`, so any snapshot taken alongside the new state is ≥ every seqno compaction judged by.
- **`Db::compact()`:**
  1. Flush the memtable.
  2. Let `bottom` = max(1, the deepest non-empty level).
  3. For each level `n` in `0..bottom` that holds tables, compact **all** of level `n` with its overlap in `n + 1`, with no trivial moves.

  Afterwards all data sits in one level, every shadowed version is gone, and every tombstone is gone (nothing is deeper).
- **`Db::stats() -> Stats`** (public; counters since open):
  ```rust
  pub struct Stats { pub levels: [LevelStats; 7], pub flush_bytes: u64,
                     pub compaction_bytes_read: u64, pub compaction_bytes_written: u64,
                     pub compactions: u64, pub trivial_moves: u64 }
  pub struct LevelStats { pub tables: usize, pub bytes: u64 }
  ```
- **Manifest rotation.**
  - After `log_and_apply` appends an edit, if the manifest file is ≥ `max_manifest_size`:
    1. allocate a number;
    2. `create_manifest` with `state.snapshot()`;
    3. `write_current`;
    4. switch the writer to the new manifest.
  - The old manifest becomes obsolete.
  - A failure here poisons, since the in-memory manifest handle may be half-switched.
- Carried over:
  - `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test --all-targets` pass before every commit, chained with `&&`.
  - Decoders and cursors never panic on bad data.
  - Internal-key comparisons use `compare_encoded`.
  - No time estimates. No co-author trailer.
  - The standard chapter and interview formats.

## Review Focus

1. **The snapshot/state race in `read_view`.** It's pinned by the threaded stress test in Task 3, which can only catch it by chance, as chapter 04 said about the load order.
2. **Tombstone resurrection.**
   - Through the drop rule: a dropped tombstone must still hide older versions in the same inputs.
   - Through input selection: a target table holding an older version of a boundary key must be an input.
   - Pinned in Tasks 1 and 2.
3. **Straddling keys at a source level ≥ 1:** input expansion, pinned in Task 1 on a hand-built version.
4. **Crash at every filesystem step of a compaction and of a manifest rotation:** acknowledged data survives, and no orphan or missing file remains. Pinned in Tasks 3 and 4.
5. **An open iterator across a compaction:** it drains its snapshot exactly, and its input files outlive it. Pinned in Task 3.

## Deviations from the spec (tell the user; recorded in Task 1)

- **Compaction runs inline, after each flush, on the flushing thread, with the writer lock held.** A write that triggers a flush also waits for the compactions it causes, so the worst-case write latency grows; the experiment measures it. The spec's background thread arrives in **M8**, together with the background flush and group commit, which need the same machinery (a work queue, `crossbeam-channel`, and versions changing under a running compaction).
- **Compaction pointers aren't persisted.** They reset at open, so after a restart a level is compacted from its first table again. LevelDB records them in the manifest.
- **No grandparent-overlap limit on output size.** LevelDB also cuts an output when it would overlap too many tables two levels down, to bound the next compaction. strata cuts on size only.
- **`smallest_snapshot` is the writer's `last_seqno`.** There are no public snapshots until M8. Open iterators don't need one, because they read their own old version's tables, which compaction never changes.

## Not in this milestone

Background threads, write stalls/slowdowns, tiered/universal compaction (the chapter compares them on paper), subcompactions, compaction of a key range, persisted compaction pointers, grandparent limits.

---

### Task 1: Options, levels and scores, picking inputs; spec amendment

**Files:**
- Create: `src/compaction/mod.rs` (module docs, `Compaction`), `src/compaction/pick.rs`, `tests/compaction.rs`
- Modify: `src/options.rs`, `src/lib.rs` (`pub use options::CompactionOptions`), `src/db/mod.rs` (validate at open), `src/sstable/builder.rs` (`estimated_size`), `src/version/set.rs` (`Version::level_bytes`, `Version::files` no longer `cfg(test)`), `docs/specs/2026-11-18-lsm-engine-design.md`

**Interfaces:**
- Produces:
  ```rust
  pub(crate) struct Compaction { pub(crate) level: usize, pub(crate) inputs: [Vec<Arc<TableFile>>; 2], pub(crate) trivial_move: bool }
  impl CompactionOptions { pub(crate) fn validate(&self) -> Result<()>; pub(crate) fn target(&self, level: usize) -> u64; }
  pub(crate) fn score(v: &Version, opts: &CompactionOptions, level: usize) -> f64;
  /// Highest score >= 1, inputs chosen and expanded; None when nothing needs compacting.
  pub(crate) fn pick(v: &Version, opts: &CompactionOptions, pointers: &[Vec<u8>; NUM_LEVELS]) -> Option<Compaction>;
  /// All of `level` plus its overlap in `level + 1`; never a trivial move. None if `level` is empty.
  pub(crate) fn whole_level(v: &Version, level: usize) -> Option<Compaction>;
  impl Version { pub(crate) fn level_bytes(&self, level: usize) -> u64; }
  impl TableBuilder { pub fn estimated_size(&self) -> u64; }  // bytes written + the open data block
  ```

- [ ] **Step 1: Write the failing tests.** Use `testutil::{build_table, version_of}` in `pick.rs`.
  - **`options_validated_at_open`** (in `tests/compaction.rs`): each of `l0_trigger = 0`, `level1_size = 0`, `level_multiplier = 1`, `table_target_size = 0` and `max_manifest_size = 0` is `InvalidArgument`.
  - **`targets_grow_by_multiplier`**:
    - `target(1) == level1_size`;
    - `target(3) == level1_size * 100` with multiplier 10;
    - a huge multiplier saturates instead of panicking.
  - **`nothing_to_do`**: 3 L0 tables with `l0_trigger = 4` gives `None`.
  - **`l0_takes_all_and_overlap`**:
    - L0 = `[a..c]`, `[b..f]`; L1 = `[a..b]`, `[c..d]`, `[g..h]`.
    - Inputs: both L0 tables plus the first two L1 tables, but not `[g..h]`.
  - **`highest_score_wins`**: L1 at 3× its target beats L0 at 2×.
  - **`pointer_round_robin`**: three L1 tables over target. Successive picks, with the pointer advanced each time, take tables 1, 2, 3, then 1 again.
  - **`pick_expands_straddling_source`**:
    - L1 A ends `k@9, k@7`; B starts `k@5`.
    - Picking A also takes B, and picking B also takes A.
  - **`target_overlap_is_by_user_key`**:
    - L1 source ends at `k@5`; the L2 table starts at `k@3`.
    - That L2 table is an input, even though `k@5 < k@3` in internal-key order.
  - **`trivial_move_when_no_overlap`**: one L1 table with nothing under it in L2 gives `trivial_move`. An L0 source never does.
  - **`whole_level_takes_everything`**.
  - **`estimated_size_grows`** (in `builder.rs`): it rises with added entries, and after `finish` the file size is at least the last estimate minus one block.
- [ ] **Step 2: Run them.** Run `cargo test --lib compaction:: sstable::builder` and `cargo test --test compaction`. Expected: compile failure.
- [ ] **Step 3: Implement** per Global Constraints.
- [ ] **Step 4: Run the tests.** Expected: PASS.
- [ ] **Step 5: Mutation checks.** Revert each and record it in the ledger:
  - (a) No boundary expansion. Expected: `pick_expands_straddling_source` fails.
  - (b) Target overlap by internal key. Expected: `target_overlap_is_by_user_key` fails.
- [ ] **Step 6: Amend the spec.** Add a "Milestone 7 additions" section with:
  - the options;
  - the scores;
  - input selection;
  - the drop rule;
  - outputs;
  - the commit order;
  - the failure policy;
  - the `read_view` change and why it's needed;
  - `Db::compact`, `Db::stats` and manifest rotation;
  - the deviations above, verbatim.

  Mark these as resolved in M7:
  - M4: "L0 grows without bound";
  - M5: "manifest rotated only at open" and "only L0 is used";
  - M6: "Level 1+ read paths run only in tests".
- [ ] **Step 7: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(compaction): options, level scores, input selection"
  ```

---

### Task 2: The merge: drop rule and output tables

**Files:**
- Create: `src/compaction/run.rs`

**Interfaces:**
- Consumes: `Compaction` (Task 1); `MergingIter`, `LevelIter` (M6); `TableBuilder::estimated_size` (Task 1).
- Produces:
  ```rust
  /// Decides each entry of a compaction's sorted input stream.
  pub(crate) struct DropRule { smallest_snapshot: SeqNo, /* last user key, last seqno for it */ }
  impl DropRule {
      pub(crate) fn new(smallest_snapshot: SeqNo) -> DropRule;
      /// `is_base` says no deeper level can hold this user key.
      pub(crate) fn keep(&mut self, key: &[u8] /* encoded internal key */, is_base: impl FnOnce(&[u8]) -> bool) -> Result<bool>;
  }
  /// Merge the inputs, apply the rule, write outputs as `{n}.sst` (numbers from `next_number`),
  /// finish each, sync the directory. Returns the opened outputs, in key order.
  pub(crate) fn write_outputs(
      fs: &dyn FileSystem, dir: &Path, c: &Compaction, version: &Version,
      smallest_snapshot: SeqNo, opts: &Options, next_number: &mut dyn FnMut() -> u64,
  ) -> Result<Vec<Arc<TableFile>>>;
  impl Version { pub(crate) fn is_base_level_for(&self, user_key: &[u8], output_level: usize) -> bool; }
  ```
  Inputs to the merge: one `iter_arc` per `inputs[0]` table, plus one `LevelIter` over `inputs[1]`.

- [ ] **Step 1: Write the failing tests** in `run.rs`.
  - **`drop_rule_matches_model`** (proptest):
    1. Generate random histories (0–200 puts and deletes over keys `a..=e`), a random `smallest_snapshot` from 0 to the top seqno, and a random set of keys that "exist deeper".
    2. Feed the history's entries in internal-key order through `DropRule`.
    3. For every snapshot `s ≥ smallest_snapshot`, the visible value of every key must be the same in the survivors as in the full history.
    4. For keys that "exist deeper", the outcome must also be the same in the survivors **with a deeper `Put` appended below** as in the full history with it.
  - **`dropped_tombstone_hides_older_versions`**: `k@9 Delete, k@5 Put, k@2 Put`, at the base level with `smallest_snapshot = 10`, leaves no survivors.
  - **`tombstone_kept_above_deeper_data`**: the same input with `is_base = false` keeps only `k@9 Delete`.
  - **`versions_newer_than_smallest_snapshot_kept`**: `k@9, k@7, k@3` with `smallest_snapshot = 8` keeps `k@9` and `k@7`, and drops `k@3`.
  - **`outputs_split_only_between_user_keys`**:
    1. Use `table_target_size = 1` and keys `a@3, a@2, a@1, b@1` with no drops (`smallest_snapshot = 0`).
    2. Expected: two outputs, `[a@3, a@2, a@1]` and `[b@1]`.
  - **`outputs_cut_near_target`**: 2,000 distinct keys at a 4 KiB target give several outputs, each ≤ target + one entry + one block. Together they hold every key in order, and their ranges don't overlap.
  - **`nothing_survives_writes_nothing`**: all tombstones at the base level give no outputs and no new file in the directory.
  - **`is_base_level_for`**: true with nothing deeper; false when an L3 table's user range contains the key; true when the key is in a gap.
- [ ] **Step 2: Run them.** Run `cargo test --lib compaction::run`. Expected: compile failure.
- [ ] **Step 3: Implement** per Global Constraints. `keep` parses keys with `key::parse_encoded`: a bad key is `Corruption`, not a panic.
- [ ] **Step 4: Run the tests.** Expected: PASS.
- [ ] **Step 5: Mutation checks.** Revert each and record it:
  - (a) A dropped tombstone doesn't update the "last seqno for this key". Expected: `dropped_tombstone_hides_older_versions` and `drop_rule_matches_model` fail.
  - (b) Tombstones are dropped without `is_base`. Expected: `tombstone_kept_above_deeper_data` and the model's deeper-key check fail.
  - (c) Cut outputs on size alone. Expected: `outputs_split_only_between_user_keys` fails.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(compaction): drop rule and output tables"
  ```

---

### Task 3: Compaction in the database: commit, reads, `compact`, `stats`

**Files:**
- Modify: `src/db/mod.rs` (`read_view`, `compact`, `stats`, the `Writer` counters and pointers), `src/db/flush.rs` (run compactions after a flush), `src/compaction/mod.rs` (`run_compaction`), `src/lib.rs` (`pub use` for `Stats`, `LevelStats`), `tests/model.rs`, the existing tests that count tables

**Interfaces:**
- Consumes: `pick`, `whole_level` (Task 1); `write_outputs` (Task 2).
- Produces:
  ```rust
  /// Writer lock held. Writes outputs, commits, installs, deletes obsolete files; updates stats and pointers.
  pub(crate) fn run_compaction(inner: &DbInner, w: &mut Writer, c: Compaction) -> Result<()>;
  /// After a flush, when `auto`: while `pick` returns Some, run it.
  pub(crate) fn maybe_compact(inner: &DbInner, w: &mut Writer) -> Result<()>;
  impl Db { pub fn compact(&self) -> Result<()>; pub fn stats(&self) -> Stats; }
  ```
  `run_compaction` lives in `src/db/` (e.g. `src/db/compact.rs`) if it needs `DbInner` internals; that's the implementer's call.

- [ ] **Step 1: Write the failing tests** in `tests/compaction.rs` (public API, `SimFs`). The small options are `memtable_size` 1 KiB, `l0_trigger` 2, `level1_size` 4 KiB, multiplier 2 and `table_target_size` 1 KiB.
  - **`l0_stays_bounded`**: 5,000 random writes leave fewer than `l0_trigger` L0 tables at the end (`stats()`). Every L1+ level has data or is empty, and every read matches a `BTreeMap`.
  - **`levels_hold_their_targets`**: after the writes, every level 1–5 is ≤ its target, or will be picked next (`score < 1` after `maybe_compact`).
  - **`compact_moves_everything_to_one_level`**:
    1. Overwrite each of 500 keys 5 times and delete every other one.
    2. Run `compact()`.
    3. `stats()` shows exactly one non-empty level.
    4. A full `iter` has `entries_examined() == rows`.
    5. Reads match the model.
  - **`trivial_move_rewrites_nothing`**: sequential inserts with auto compaction raise `trivial_moves`, and moved tables keep their file numbers.
  - **`reopen_after_compaction`**: data and level layout are the same after reopen. This also checks that recovery opens tables at every level.
  - **`iterator_survives_compaction`**:
    1. Open an iterator.
    2. Write enough to trigger several compactions.
    3. The iterator drains exactly its snapshot.
    4. While it's alive, its tables exist on disk.
    5. After it's dropped, the next flush removes them.
  - **`crash_at_every_step_of_a_compaction`**:
    - For each `n`, `kill_after(n)` during the write that triggers a compaction, then `crash()` and `crash_reordered(seed)`, then reopen.
    - Every write acknowledged under `SyncPolicy::Always` reads back.
    - No `.sst` outside the manifest is left after open.
    - Loop until a run completes with no kill.
  - **`failed_compaction_does_not_poison`**:
    1. Corrupt a data block of an L0 table.
    2. The write whose flush triggers the compaction returns `Err(Corruption)` and isn't applied.
    3. A later small write that doesn't flush succeeds.
    4. Reads of other keys work.
    5. No output table from the failed attempt remains.
  - **`failed_manifest_append_poisons`**: `fail_next_append` on the compaction's edit gives `Poisoned` on the next write.
  - **`reads_never_miss_during_compaction`** (threaded stress):
    - One writer overwrites `k` with increasing values, with tiny sizes so it constantly flushes and compacts.
    - Four readers loop on `get(k)` and must always see `Some`, with values that never go backwards.
    - Run until the writer has done 20,000 writes.
  - Adjust the existing tests: run the suite. Any test that asserts table counts or `sources()` and now fails is testing flushes, not compaction, so set `compaction.auto = false` there and list each one in the ledger. Expect `streaming_counters` among them.
  - In `tests/model.rs`:
    - use the small options above (memtable 256 bytes, as now);
    - add `Op::Compact` with weight 1.

    No separate overlap check is needed: the manifest refuses an overlapping L1+ edit, so a bad compaction fails the op loudly.
- [ ] **Step 2: Run them.** Run `cargo test --test compaction --test model`. Expected: compile failure.
- [ ] **Step 3: Implement.**
  - `read_view` under one guard, with its comment rewritten to give the compaction argument.
  - `run_compaction`: the commit order, the failure policy, stats, and the pointer update.
  - `flush_locked` calls `maybe_compact` after a successful flush. `Db::flush` therefore compacts too; `open` and `close` don't.
  - `Db::compact` and `Db::stats`.
  - `smallest_snapshot = w.last_seqno`.
  - Time the model test before and after, and record both in the ledger.
- [ ] **Step 4: Run the tests.** Run `cargo test --all-targets`. Expected: PASS.
- [ ] **Step 5: Mutation checks.** Revert each and record it:
  - (a) Skip `sync_dir` before the manifest edit. Expected: `crash_at_every_step_of_a_compaction` fails, with `crash_reordered` losing an output the manifest names.
  - (b) Delete input files without checking held versions (pass the current version's tables only). Expected: `iterator_survives_compaction` fails.
  - (c) `read_view` back to "seqno, then state, no guard". Expected: `reads_never_miss_during_compaction` *may* fail. Record how many runs out of 10 caught it; a race test is evidence, not proof.
  - (d) Poison on any compaction error. Expected: `failed_compaction_does_not_poison` fails.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(db): leveled compaction after flushes; compact, stats; reads take seqno and state together"
  ```

---

### Task 4: Manifest rotation by size

**Files:**
- Modify: `src/version/set.rs` (`VersionSet` rotates in `log_and_apply`; it needs `fs`, `dir` and `max_manifest_size`), `src/db/recovery.rs` (construction), `tests/manifest.rs`

**Interfaces:**
- Produces: `VersionSet::log_and_apply` may switch manifests; `VersionSet::manifest_number()` reflects the switch, so `delete_obsolete_files` removes the old one.

- [ ] **Step 1: Write the failing tests** in `tests/manifest.rs`, with `max_manifest_size` = 512 bytes:
  - **`manifest_rotates_by_size`**:
    - Many flushes produce more than one manifest number over time.
    - At any moment there's exactly one `MANIFEST-*` after cleanup, and `CURRENT` names it.
    - Reopen restores the data and the levels.
  - **`crash_at_every_step_of_a_rotation`**: `kill_after(n)` across the flush that rotates, then `crash()` and `crash_reordered(seed)`, then reopen. Acknowledged writes survive, and `CURRENT` names a complete manifest.
  - **`rotated_manifest_is_one_snapshot`**: the new manifest's first record equals `state.snapshot()`, read back with `read_manifest`.
- [ ] **Step 2: Run them.** Expected: FAIL (one manifest only).
- [ ] **Step 3: Implement** per Global Constraints, reusing `create_manifest` and `write_current` from open.
- [ ] **Step 4: Run the tests.** Run `cargo test --all-targets`. Expected: PASS.
- [ ] **Step 5: Mutation check.** Call `write_current` before the new manifest's contents are synced (`create_manifest` without its `sync`). Expected: `crash_at_every_step_of_a_rotation` fails. Revert and record it.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(version): rotate the manifest by size"
  ```

---

### Task 5: Experiment, chapter 07, interview notes, README, older chapters

**Files:**
- Create: `examples/compaction_demo.rs`, `docs/learn/07-compaction.md`, `docs/interview/07-compaction.md`
- Modify:
  - `README.md` (status, the `compaction_demo` command, "Next");
  - `examples/scan_demo.rs` (pin `compaction.auto = false`, so chapter 06's numbers still reproduce, and say why in a comment);
  - other examples that count tables, if any;
  - `docs/learn/04-bloom-and-flush.md` (§3.10 `read_view`, and the deviations row "L0 grows without bound" marked done);
  - `docs/learn/05-manifest-and-versions.md` (only L0 used; rotation; reference-held deletion now protects iterators across compactions);
  - `docs/learn/06-iterators.md` (L1+ read paths now live; the `read_view` order);
  - `docs/interview/04-bloom-and-flush.md` and `docs/interview/06-iterators.md`, wherever they state the old `read_view` argument.

- [ ] **Step 1: Write `examples/compaction_demo.rs`.** Use the real filesystem in a temp directory, and default options unless stated.
  - **Part 1: write amplification.**
    1. Fill 200,000 random keys with 100-byte values, then overwrite all of them once.
    2. Run it with multipliers 4 and 10, and with auto compaction off.
    3. Print the user bytes written, `flush_bytes`, `compaction_bytes_written`, write amplification (`(flush + compaction) / user`), tables per level, and the time.
  - **Part 2: read and space amplification.** Use scan_demo's "5 overwrites" workload, auto off versus auto on versus after `compact()`. Print:
    - the number of tables;
    - `sources()` and entries examined per row;
    - the time for 1,000 random `get`s;
    - bytes on disk ÷ bytes of live data.
  - **Part 3: tombstones.** Delete every other key, then print entries examined per row and bytes on disk, before and after `compact()`.
  - **Part 4: the cost of running inline.** Record the latency of every `put` in Part 1 and print p50, p99 and max, with auto on versus off.
  - Run: `cargo run --release --example compaction_demo`. Expected:
    - write amplification is well above 1 with compaction on. Print both multipliers; the chapter explains the result either way: a bigger multiplier means fewer levels, but more rewriting per level;
    - with compaction, entries per row and space amplification fall back to about 1;
    - the max write latency with auto on is far above p99, which is the case for M8's background thread.
- [ ] **Step 2: Write chapter 07.** Use the standard sections. Cover:
  - why compaction exists: the three amplifications, with chapter 06's numbers as the problem;
  - leveled versus tiered (universal) compaction, compared on write, read and space amplification;
  - why strata picks leveled;
  - level targets and scores, and why L0 is scored by file count;
  - choosing inputs:
    - all of L0, and why;
    - round-robin pointers;
    - straddling keys and input expansion;
    - target overlap by user key;
    - trivial moves;
  - the drop rule: shadowed versions, `smallest_snapshot` (and what M8 changes), tombstones and the base-level check, and the resurrection bug;
  - cutting outputs only between user keys;
  - the commit order, crashes at every step, and the failure policy (why a corrupt input doesn't poison);
  - the `read_view` race compaction creates, and the fix;
  - manifest rotation;
  - the experiment's real numbers;
  - the deviations table, each with the milestone that addresses it.
- [ ] **Step 3: Write the interview notes.** 8 Q&As in the established format. Topics:
  - leveled versus tiered compaction;
  - write amplification in leveled compaction, and estimating it;
  - when a tombstone can be dropped;
  - how compaction interacts with snapshots;
  - picking compaction inputs, including straddling keys;
  - making compaction crash-safe;
  - why compaction can break a reader that wasn't broken before;
  - what happens to latency when compaction falls behind or runs inline.
- [ ] **Step 4: Update `README.md` and the older chapters' notes** listed above, each as a "Changed in milestone 7" note.
- [ ] **Step 5: Commit and push.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "docs: chapter 07 compaction, amplification experiment" && git push
  ```
  Expected: CI is green on ubuntu-latest, macos-latest and msrv 1.89.
- [ ] **Step 6: Stop.** Ask the user for questions on chapter 07 before planning milestone 8.
