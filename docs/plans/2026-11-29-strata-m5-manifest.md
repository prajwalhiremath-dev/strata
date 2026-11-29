# strata Milestone 5: Version set, manifest and `CURRENT`. Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace "every `.sst` in the directory is live" with a **manifest**: a log of `VersionEdit` records saying which tables are live at which level, which logs are already flushed, and where the file and sequence counters stand. `CURRENT` names the live manifest. Reads search an immutable **`Version`** (the live tables, per level). A table file is deleted only once no `Version` that a reader might still hold refers to it.

**Architecture:**

- **One commit point per change.** A flush is committed when its edit is synced into the manifest. An open is committed when `CURRENT` is renamed to name the new manifest. Before the commit point, the new files are orphans that the next open deletes. After it, the old files are leftovers that the next open deletes.
- **Tables are written directly as `{n:06}.sst`.** The `.sst.tmp` name and rename from M4 go away: a half-written table is just an orphan, because the manifest doesn't list it.
- **`log_number` replaces M4's replay-skip rule.** Each flush's edit records `log_number = N`: every log numbered below `N` is fully in tables. Open replays only logs numbered `N` and above.
- **A fresh manifest at every open.** Open writes a new `MANIFEST-{n:06}` whose first record is a snapshot of the whole state, then points `CURRENT` at it. Old manifests are never appended to, for the same reason old logs never are: a torn tail can't be safely written after.
- **Versions are immutable** and shared via `Arc`. `ReadState` becomes `{ mem, imm, version: Arc<Version> }`. The `VersionSet` (owned by the writer) keeps `Weak` references to every version it installed, so it can tell which tables some reader may still be using.

**Tech Stack:** Rust ≥ 1.89, `crc32fast` 1, `parking_lot` 0.12. Dev: `proptest` 1, `tempfile` 3. No new dependencies.

**Spec:** `docs/specs/2026-11-18-lsm-engine-design.md` ("Version set / manifest", "Recovery on `open`"). Task 1 amends it with this milestone's additions and the deviations below.

## Global Constraints

- **File names** (one number space, shared with logs and tables):
  - `{n:06}.log`: a write-ahead log.
  - `{n:06}.sst`: a table.
  - `MANIFEST-{n:06}`: a manifest.
  - `CURRENT`: exactly `MANIFEST-{n:06}\n`, the live manifest's name plus one newline.
  - `CURRENT.tmp`: `CURRENT` being replaced.
  - `LOCK`: unchanged.
  - `*.sst.tmp`: no longer written or recognised.
- **Manifest file format:** the WAL record format from chapter 02 (32 KiB blocks, CRC per fragment). One `VersionEdit` per record.
- **`VersionEdit` encoding:** a sequence of `tag (varint32)` then that tag's fields:

  | tag | field | contents |
  |---|---|---|
  | 1 | `log_number` | varint64 |
  | 2 | `next_file_number` | varint64 |
  | 3 | `last_sequence` | varint64 |
  | 4 | new file | level varint32, number varint64, file_size varint64, smallest (varint32 length + bytes), largest (same) |
  | 5 | deleted file | level varint32, number varint64 |

  - Encoding order is fixed: tags 1, 2, 3 (each only if set), then deleted files in ascending `(level, number)`, then new files in the order added.
  - Decoding fails with `Corruption` on:
    - an unknown tag;
    - a field cut off by the end of the record;
    - tag 1, 2 or 3 appearing twice;
    - a level `≥ NUM_LEVELS` (`NUM_LEVELS = 7`);
    - `smallest` or `largest` shorter than 8 bytes, or `smallest > largest` in internal-key order (`compare_encoded`).
  - Decoders never panic.
- **Replaying a manifest** (every edit in order, onto an empty state) fails with `Corruption` when:
  - a file is added twice, or deleted while not present at that level;
  - after the last edit, `log_number`, `next_file_number` or `last_sequence` has never been set;
  - after the last edit, any live file number, or `log_number`, is `≥ next_file_number`;
  - the manifest has damage followed by valid records (always, whatever `paranoid_checks` says).
  
  A torn tail (an edit cut off by a crash) is ignored: it was never synced, so nothing relied on it.
- **`CURRENT` is replaced in this order:**
  1. Write `CURRENT.tmp`.
  2. Sync it.
  3. `sync_dir`, so the new manifest, the new log and any new table named in it are durable first.
  4. Rename `CURRENT.tmp` → `CURRENT`.
  5. `sync_dir`.

  `CURRENT` that is empty, lacks the final newline, holds anything else, or names a manifest that doesn't exist is `Corruption`.
- **Opening a new database.**
  - "New" means there is no `CURRENT` **and no `*.log` or `*.sst`** in the directory. Delete any stray `MANIFEST-*` and `CURRENT.tmp`.
  - Write `MANIFEST-000001` containing one edit: `log_number 0`, `next_file_number 2`, `last_sequence 0`. Point `CURRENT` at it.
  - Then continue with the normal open path below. No log is created before `CURRENT` is durable.
  - No `CURRENT` but a `*.log` or `*.sst` present is `Corruption("CURRENT is missing")`. That covers milestone 4 directories (no migration), and a `CURRENT` lost to damage.
- **Open path** (after the lock):
  1. Read `CURRENT` and replay its manifest into a `ManifestState`.
  2. `next_file_number = max(manifest's next_file_number, highest number of any *.log, *.sst or MANIFEST-* in the directory + 1)`. A crashed open can leave orphans numbered above the old manifest's counter.
  3. Open every live table. A listed table that is missing, whose size differs from its `file_size`, or whose `max_seqno > last_sequence`, is `Corruption`.
  4. Replay logs with number `≥ log_number`, in order, into a memtable. An entry with seqno `≤ last_sequence` is `Corruption` ("log entry already covered by the manifest"): under the invariant it can't happen.
  5. If the memtable isn't empty, write it as table `T` (add to L0).
  6. Create a new log `L`.
  7. Create `MANIFEST-M` with one snapshot edit of everything: all live files, `log_number = L`, `next_file_number`, `last_sequence = max(manifest's, highest replayed)`. Sync it.
  8. Replace `CURRENT` (above). **This is the commit point.**
  9. Delete obsolete files.
- **A table becomes live** (flush or open) in this order:
  1. Create `{n}.sst`.
  2. `finish` (syncs contents).
  3. `sync_dir`.
  4. Only then may an edit naming it be synced.
- **Flush** (writer lock held):
  1. New log `N`, `sync_dir`.
  2. Rotate `mem` → `imm`.
  3. Write table `T` as above.
  4. Append the edit `{add L0 T, log_number N, next_file_number, last_sequence}` to the manifest and sync it. **This is the commit point.**
  5. Install the new version: the read state becomes `{mem, imm: None, version: new}`.
  6. Delete obsolete files.

  Any failure poisons the writer, as in M4. A failed manifest append also poisons, because the manifest may now end in a partial record.
- **Obsolete files** are deleted with no directory sync: the next open would delete them again. They are:
  - logs numbered below `log_number`;
  - manifests other than the current one;
  - `CURRENT.tmp`;
  - tables not referenced by the current version **or by any version a reader still holds** (an upgradable `Weak`).
- **L0 order:** newest first means highest file number first.
- **Format:** the table footer v2 is unchanged. `max_seqno` stays as a consistency check.
- Carried over:
  - `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` (clippy ≥ 1.100, as CI) and `cargo test --all-targets` pass before every commit, chained with `&&`.
  - Decoders never panic.
  - Internal-key comparisons use `compare_encoded`.
  - No time estimates. No co-author trailer.
  - The standard chapter and interview formats.

## Review Focus

1. **A crash at every step, plain and reordered,** of: a first-ever open, an open with data, and a flush. Every acknowledged write is present, nothing else appears, and the next open succeeds. Pinned in Task 6.
2. **The manifest, not the directory, decides what's live.** A valid table that the manifest doesn't list is ignored and deleted. A listed table that's missing is `Corruption`. Pinned in Task 6.
3. **A reader holding an old version keeps reading** after a newer version dropped its tables and obsolete files were deleted, including after the directory is synced. Pinned in Task 4.
4. **`CURRENT` replacement is atomic under the stricter `SimFs`:** a crash mid-swap leaves the old or the new `CURRENT`, both naming existing manifests. Pinned in Tasks 1 and 6.
5. **Manifest damage:** a torn tail is ignored, damage in the middle is `Corruption`, and arbitrary bytes never panic. Pinned in Tasks 2 and 3.

## Deviations from the spec (tell the user; recorded in Task 1)

- **Tables lose the `.sst.tmp`-then-rename step from M4.** The manifest edit is the commit point now, so a half-written table is an orphan, not a risk. Chapter 04 §3.6 and §5 get a "Changed in milestone 5" note.
- **M4's replay-skip invariant is replaced by `log_number`.** Chapter 04 §3.8 gets a note.
- **Milestone 4 directories are refused** ("CURRENT is missing"), with no migration.
- **The manifest is rotated only at open.** Each flush adds about 60 bytes; size-based rotation comes when compaction makes edits frequent (M7).
- **`Version` has 7 levels but only L0 is used** until compaction (M7). Deleted-file edits and reference-counted deletion are built and tested now, but only tests exercise them until M7.
- **Table files are opened once per open and kept open** (one descriptor per live table). A table cache with a size limit is out of scope.

## Not in this milestone

Compaction, background threads, size-based manifest rotation, a table cache, reading `max_seqno`-free tables, migration of M4 directories.

---

### Task 1: `SimFs` models a rename that replaces a file; spec amendment

**Why first:** M5 renames `CURRENT.tmp` over `CURRENT` at every open. Today `SimFs::rename` overwrites `files[to]` at once, and the name `to` was already durable. So an unsynced replace survives a crash with the *new* contents. A missing `sync_dir` around the swap would be invisible, the same trap as M4's missed sync after the rename.

**Files:**
- Modify: `src/fs/sim.rs`, `docs/specs/2026-11-18-lsm-engine-design.md`

- [ ] **Step 1: Write the failing tests** in `sim.rs`:
  - **`unsynced_replacing_rename_undone_by_crash`.**
    1. Sync `a` ("new") and `b` ("old"), and `sync_dir`.
    2. Rename `a` onto `b`, then crash.
    3. Expect `b` to read "old", and `a` to be back with "new".
  - **`synced_replacing_rename_survives_crash`.** Same, with `sync_dir` before the crash. Expect `b` = "new", and `a` gone.
  - **`reordered_crash_replacing_rename_is_atomic`.** Over seeds 0..64, after `crash_reordered`, each outcome is either (`a` = "new", `b` = "old") or (no `a`, `b` = "new"). Both outcomes occur.
  - Keep `rename_replaces_target` passing: before any crash, `b` reads "new".
- [ ] **Step 2: Run them.** Run `cargo test --lib fs::sim`. Expected: the two crash tests FAIL.
- [ ] **Step 3: Implement.** When `rename` replaces a durable `to`, keep the replaced contents aside as `(from, to, old SimFile)` until a `sync_dir` of that directory drops it.
  - **`crash()`:** restore the old contents of `to`. `from` comes back by itself, because its name is still durable.
  - **`crash_reordered`:** decide each replacing rename with **one** coin flip, applied as a unit:
    - kept: `to` has the new contents, and `from` is gone;
    - undone: `to` has the old contents, and `from` is back.
  
  Exclude those `from` names from the per-name flips. Update the doc comments (the "not modelled" note on `rename` goes away).
- [ ] **Step 4: Run the tests.** Run `cargo test --all-targets`. Expected: PASS.
- [ ] **Step 5: Amend the spec.** Add a "Milestone 5 additions" section: the file names, edit encoding, replay rules, `CURRENT` replacement order, new-database rule, open path, flush order, obsolete-file rule, and the deviations above, verbatim. Mark "Recovery on `open`" step 2 as "logs with number ≥ `log_number`".
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(fs): SimFs undoes an unsynced rename over an existing file on crash"
  ```

---

### Task 2: `VersionEdit` encoding

**Files:**
- Create: `src/version/mod.rs` (module docs, `NUM_LEVELS`), `src/version/edit.rs`
- Modify: `src/lib.rs` (`pub mod version`)

**Interfaces:**
- Produces, public in `strata::version`, so the chapter's example can print a manifest:
  ```rust
  pub const NUM_LEVELS: usize = 7;
  #[derive(Clone, Debug, PartialEq, Eq)]
  pub struct FileMeta { pub number: u64, pub file_size: u64, pub smallest: Vec<u8>, pub largest: Vec<u8> } // internal keys
  #[derive(Clone, Debug, Default, PartialEq, Eq)]
  pub struct VersionEdit {
      pub log_number: Option<u64>,
      pub next_file_number: Option<u64>,
      pub last_sequence: Option<SeqNo>,
      pub deleted_files: BTreeSet<(usize, u64)>, // (level, number)
      pub new_files: Vec<(usize, FileMeta)>,      // (level, meta)
  }
  impl VersionEdit {
      pub fn encode(&self) -> Vec<u8>;
      pub fn decode(src: &[u8]) -> Result<VersionEdit>;
  }
  impl fmt::Display for VersionEdit // one line, e.g. "log 12, next 14, last_seq 5031, +L0 #13 (40512 B)"
  ```

- [ ] **Step 1: Write the failing tests** in `edit.rs`:
  - **`round_trip`** (proptest): any edit with levels `< 7` and valid key pairs survives `decode(encode(e)) == e`.
  - **`exact_bytes`**: `{log_number: 5, next_file_number: 9}` encodes to `[1, 5, 2, 9]`. One new file at L0 `#7`, size 300, keys `k1`/`k2` (as internal keys `@1 Put`) encodes as tag 4, then `0, 7, 0xAC 0x02`, then each key as length + bytes.
  - **`rejects`**: each of these is `Corruption`:
    - an unknown tag 6;
    - a truncated varint;
    - a truncated key;
    - level 7;
    - a 7-byte key;
    - `smallest > largest`;
    - tag 1 twice.
  - **`empty_edit_is_empty_bytes`**.
  - **`arbitrary_bytes_never_panic`** (proptest).
- [ ] **Step 2: Run them.** Run `cargo test --lib version::edit`. Expected: compile failure.
- [ ] **Step 3: Implement** with `crate::coding` varints, per Global Constraints.
- [ ] **Step 4: Run the tests.** Run `cargo test --lib version::edit`. Expected: PASS.
- [ ] **Step 5: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(version): VersionEdit encoding"
  ```

---

### Task 3: Manifest and `CURRENT` files

**Files:**
- Create: `src/version/manifest.rs`
- Modify: `src/db/files.rs` (`FileKind::Manifest`, `manifest_name`, `CURRENT`, `CURRENT_TMP`; drop `TempTable`/`temp_table_name`)

**Interfaces:**
- Produces:
  ```rust
  // files.rs
  pub(crate) enum FileKind { Log, Table, Manifest }
  pub(crate) fn manifest_name(n: u64) -> String;                       // "MANIFEST-000005"
  pub(crate) const CURRENT: &str = "CURRENT"; pub(crate) const CURRENT_TMP: &str = "CURRENT.tmp";
  // manifest.rs
  /// Every complete edit in a manifest: torn tail ignored, mid-file damage or a bad edit -> Corruption.
  pub fn read_manifest(fs: &dyn FileSystem, path: &Path) -> Result<Vec<VersionEdit>>;   // public, for the example
  pub(crate) fn read_current(fs: &dyn FileSystem, dir: &Path) -> Result<Option<u64>>;   // None = no CURRENT
  pub(crate) fn write_current(fs: &dyn FileSystem, dir: &Path, manifest_number: u64) -> Result<()>; // the 5 steps
  pub(crate) fn create_manifest(fs: &dyn FileSystem, dir: &Path, number: u64, snapshot: &VersionEdit) -> Result<WalWriter>; // writes + syncs
  pub(crate) fn delete_obsolete_files(fs: &dyn FileSystem, dir: &Path, log_number: u64, manifest_number: u64, live_tables: &BTreeSet<u64>) -> Result<()>;
  ```

- [ ] **Step 1: Write the failing tests** in `manifest.rs`:
  - **`manifest_round_trip`**: three edits written, three read back.
  - **`torn_tail_ignored`**: append half a record, then the first records still read back.
  - **`mid_file_damage_is_corruption`**: flip a byte in record 1 of 3.
  - **`current_round_trip`**, and **`current_rejects`**: each of these is `Corruption`:
    - an empty file;
    - no newline;
    - `"MANIFEST-12x\n"`;
    - `"foo\n"`;
    - a `CURRENT` naming a manifest that doesn't exist (checked by the caller, in Task 5).
  - **`write_current_crash_points`**: with `kill_after(n)` for every `n` through `write_current`, then plain `crash()` and then `crash_reordered(seed)`, `read_current` returns either the old number or the new one, never an error.
  - **`obsolete_files`**: in a directory with logs 3 and 5, manifests 4 and 6, tables 1 and 2, `CURRENT.tmp`, and `LOCK`, run with `log_number 5`, `manifest 6` and `live {2}`. Left behind: `000005.log`, `MANIFEST-000006`, `000002.sst` and `LOCK`.
  - In `files.rs`: names round-trip, and `"MANIFEST-"` and `"MANIFEST-+1"` are ignored.
- [ ] **Step 2: Run them.** Run `cargo test --lib version::manifest db::files`. Expected: compile failure.
- [ ] **Step 3: Implement** per Global Constraints.
- [ ] **Step 4: Run the tests.** Expected: PASS.
- [ ] **Step 5: Mutation check.** In `write_current`, drop the `sync_dir` *before* the rename. Expected: `write_current_crash_points` fails under `crash_reordered`. Revert and record it.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(version): manifest and CURRENT files"
  ```

---

### Task 4: `ManifestState`, `Version`, `VersionSet`

**Files:**
- Create: `src/version/state.rs` (`ManifestState`), `src/version/set.rs` (`Version`, `VersionSet`, `TableFile`)
- Modify: `src/version/mod.rs`

**Interfaces:**
- Consumes: `VersionEdit`, `FileMeta`, `Table` (Task 2); `delete_obsolete_files`, `create_manifest` (Task 3).
- Produces (crate-internal):
  ```rust
  // state.rs: what the manifest says, with no files opened
  pub(crate) struct ManifestState {
      pub(crate) levels: [BTreeMap<u64, FileMeta>; NUM_LEVELS],
      pub(crate) log_number: Option<u64>, pub(crate) next_file_number: Option<u64>, pub(crate) last_sequence: Option<SeqNo>,
  }
  impl ManifestState {
      fn apply(&mut self, edit: &VersionEdit) -> Result<()>;  // duplicate add / missing delete -> Corruption, state unchanged
      fn check_complete(&self) -> Result<()>;                // the "after the last edit" rules
      fn snapshot(&self) -> VersionEdit;                     // every live file + the three counters
  }
  // set.rs
  pub(crate) struct TableFile { pub(crate) meta: FileMeta, pub(crate) table: Table }
  pub(crate) struct Version { levels: [Vec<Arc<TableFile>>; NUM_LEVELS] } // L0 sorted by number descending
  impl Version {
      fn files(&self, level: usize) -> &[Arc<TableFile>];
      /// A new version: `edit`'s deletions removed, its additions taken from `added` (matched by number).
      fn apply(&self, edit: &VersionEdit, added: &[Arc<TableFile>]) -> Version;
  }
  pub(crate) struct VersionSet { /* state, current: Arc<Version>, held: Vec<Weak<Version>>, manifest: WalWriter, manifest_number */ }
  impl VersionSet {
      fn current(&self) -> Arc<Version>;
      fn new_file_number(&mut self) -> u64;
      fn last_sequence(&self) -> SeqNo;
      /// Validate against the state, append + sync the encoded edit, then install the new version.
      fn log_and_apply(&mut self, edit: VersionEdit, added: Vec<Arc<TableFile>>) -> Result<Arc<Version>>;
      /// Numbers of every table in the current version or any version still held (via `Weak`).
      fn live_tables(&mut self) -> BTreeSet<u64>;            // also prunes dead `Weak`s
  }
  ```

- [ ] **Step 1: Write the failing tests.**
  - In `state.rs`:
    - **`apply_add_delete`**.
    - **`rejects_duplicate_add_and_missing_delete`**: the state is unchanged after the rejected edit.
    - **`check_complete_rules`**: a missing counter, a file number `≥ next_file_number`, and `log_number ≥ next_file_number` are each `Corruption`.
    - **`snapshot_replays_to_same_state`**: applying `snapshot()` to an empty state gives an equal state.
  - In `set.rs`:
    - **`l0_newest_first`**: add `#3`, `#9`, `#5`, then `files(0)` gives numbers `[9, 5, 3]`.
    - **`log_and_apply_appends_and_installs`**: after it, the manifest file holds one more record, and `current()` has the new file.
    - **`rejected_edit_changes_nothing`**: a duplicate add returns `Corruption`, nothing is appended, and `current()` is unchanged.
    - **`held_version_keeps_tables_live`** (behavioural, on `SimFs`):
      1. Install a version with tables `#2` and `#3`.
      2. A "reader" clones `current()`.
      3. Install an edit deleting `#2`.
      4. `live_tables()` still contains 2.
      5. Run `delete_obsolete_files` (Task 3) with `live_tables()`, then `sync_dir`.
      6. The reader can still `get` from `#2`.
      7. Drop the reader. `live_tables()` drops 2, and the pass deletes `000002.sst`.
- [ ] **Step 2: Run them.** Run `cargo test --lib version::`. Expected: compile failure.
- [ ] **Step 3: Implement.** Use `[(); NUM_LEVELS].map(|_| ...)` for the arrays. `log_and_apply` order:
  1. Clone the state and `apply` the edit (validation).
  2. Append the record, then sync. Return the error on failure: the caller poisons.
  3. Commit the cloned state.
  4. Build and install `current`, and push its `Weak`.
- [ ] **Step 4: Run the tests.** Run `cargo test --lib version::`. Expected: PASS.
- [ ] **Step 5: Mutation check.** Make `live_tables` look at `current` only. Expected: `held_version_keeps_tables_live` fails, because the reader's `get` errors after the `sync_dir`. Revert and record it in the ledger.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(version): immutable versions, version set, reference-held tables"
  ```

---

### Task 5: Open and flush through the manifest

**Files:**
- Modify: `src/db/mod.rs`, `src/db/recovery.rs`, `src/db/flush.rs`, `tests/flush.rs`, `tests/recovery.rs`

**Interfaces:**
- Consumes: everything from Tasks 2–4. The flush and open both end with `delete_obsolete_files`, which also deletes the old log.
- Produces:
  - `ReadState { mem, imm, version: Arc<Version> }`.
  - `Writer` gains `versions: VersionSet` and loses `next_file_number` (now `versions.new_file_number()`). `log_number` stays on `Writer`.
  - `write_table` loses the temp name: create `{n}.sst`, `finish`, `sync_dir`, and return `Arc<TableFile>`.
  - The read path walks `version.files(level)` for level `0..NUM_LEVELS`; only L0 is non-empty.

- [ ] **Step 1: Update and write the failing tests** in `tests/flush.rs` (new helper: `fn manifest_files(fs) -> Vec<String>`):
  - **`fresh_database_layout`**: a new database's directory is exactly `CURRENT`, `LOCK`, one `MANIFEST-*` and one `.log`. `CURRENT` names that manifest.
  - **`flush_is_recorded_in_the_manifest`**: put, then flush. The current manifest (through `strata::version::read_manifest`) ends with an edit adding L0 `#n` that matches the new `.sst`, and `log_number` equal to the live log's number.
  - **`manifest_rotates_at_open`**: after reopening 5 times, there is exactly one manifest, its number is above the first one, and its first edit lists every live table.
  - **`stale_log_below_log_number_is_ignored`** (replaces `table_and_old_log_together_replay_same_state`):
    1. Save a copy of the log.
    2. Reopen, which flushes the log and deletes it.
    3. Put the saved copy back under its old number.
    4. Reopen. The data is equal, the copied log is gone, and the entry count shows no duplicates.
  - Keep passing: `reopen_moves_data_into_a_table` (layout expectations updated), `tombstone_*`, `newest_version_wins_across_tables`, every write-path test, and `tests/model.rs`.
  - In `src/db/mod.rs`: rebase `replay_rejects_out_of_range_seqno` onto an opened-then-closed database. Append the bad record to its live log; otherwise "no `CURRENT`" would fail first and the test would pass for the wrong reason.
- [ ] **Step 2: Run them.** Run `cargo test --all-targets`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement** the open path, the flush order and the new-database rule exactly as in Global Constraints.
  - Delete M4's skip-invariant comment and the `table_max` logic. The seqno `≤ last_sequence` check takes their place.
  - Update the module docs in `db/mod.rs`, `recovery.rs` and `flush.rs`.
- [ ] **Step 4: Run the tests.** Run `cargo test --all-targets`. Expected: PASS.
- [ ] **Step 5: Mutation checks.** Revert each and record it in the ledger:
  - (a) Replay every log, ignoring `log_number`. Expected: `stale_log_below_log_number_is_ignored` fails, with `Corruption` from the seqno check.
  - (b) Flush deletes the old log before the manifest edit is synced. Expected: `crash_at_every_step_of_flush` fails.
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(db): open and flush through the manifest; versions in the read state"
  ```

---

### Task 6: The manifest decides what's live; crash at every step

**Files:**
- Modify: `src/db/recovery.rs`, `tests/flush.rs`; create `tests/manifest.rs`

- [ ] **Step 1: Write the failing tests** in `tests/manifest.rs`:
  - **`orphan_table_is_ignored_and_deleted`**:
    1. Copy a live `.sst` to an unused number such as `000090.sst`, with `copy_file`, so it's a valid table holding real keys.
    2. Delete one of those keys through the API, flush, and reopen.
    3. The key stays deleted, so the orphan's copy didn't come back, and `000090.sst` is gone.
  - **`listed_table_missing_is_corruption`**: remove a live `.sst`, then `open` is `Corruption`.
  - **`listed_table_wrong_size_is_corruption`**: truncate a live `.sst` by 1 byte, then `open` is `Corruption`.
  - **`missing_current_with_data_is_corruption`**: remove `CURRENT` from a database with data, then `open` is `Corruption`, and the message names `CURRENT`.
  - **`m4_directory_is_rejected`** (replaces `version_1_table_is_rejected`): a `000001.log` and `000002.sst` with no `CURRENT` give `Corruption("CURRENT is missing")`.
  - **`stray_files_from_a_crashed_first_open_are_cleaned`** (replaces `leftover_temp_table_is_removed`): `MANIFEST-000001` and `CURRENT.tmp` only, then `open` succeeds as a new database, and both strays are gone or replaced.
  - **`current_naming_missing_manifest_is_corruption`**.
  - **`damaged_manifest_is_corruption`**: flip a byte in the middle of a manifest with several edits. `open` is `Corruption` with `paranoid_checks: false`.
  - **`torn_manifest_tail_opens`**: append half a record to the current manifest, then reopen. The data is equal.
  - **`file_numbers_never_reused`**: kill an open after it created its new manifest, then crash. On the next open, every new file's number is above every file present before it.
  - **`crash_at_every_step_of_first_open`**: for each `n`, on a fresh `SimFs`, `kill_after(n)` then `open`, then plain crash, then open again. Repeat with `crash_reordered(seed)` for 4 seeds. The second open always succeeds, and the database is empty. Stop at the first `n` where the first open succeeds.
  - In `tests/flush.rs`:
    - `crash_at_every_step_of_open` and `reordered_crash_at_every_step_of_open` keep their contents checks. They also check that the second open succeeds, and that after it the directory holds exactly the files the current manifest lists, plus one log, `CURRENT` and `LOCK`.
    - `crash_at_every_step_of_flush` likewise.
    - Rebase `huge_file_number_is_corruption_not_overflow` onto an opened-then-closed database, so the number check, not "CURRENT is missing", is what fails.
- [ ] **Step 2: Run them.** Run `cargo test --test manifest --test flush`. Expected: the size, `max_seqno`, missing-`CURRENT`, stray-cleanup and file-number tests FAIL. The orphan test may already pass, because Task 5's obsolete-file pass deletes unlisted tables. Mutation (a) in Step 5 is what proves it tests the right thing.
- [ ] **Step 3: Implement** the remaining Global Constraints:
  - the directory-wide `next_file_number`;
  - the size and `max_seqno` checks;
  - the new-database rule's stray cleanup and the missing-`CURRENT` rule.
- [ ] **Step 4: Run the tests.** Run `cargo test --all-targets`. Expected: PASS.
- [ ] **Step 5: Mutation checks.** Revert each and record it in the ledger:
  - (a) Open loads tables from the directory listing instead of the manifest. Expected: `orphan_table_is_ignored_and_deleted` fails.
  - (b) `write_table` skips its `sync_dir`. Expected: `crash_at_every_step_of_flush` fails under reordered crashes, because the listed table is missing.
  - (c) `next_file_number` ignores the directory. Expected: `file_numbers_never_reused` fails.
  - (d) Bootstrap creates the log before `CURRENT`. Expected: `crash_at_every_step_of_first_open` fails with "CURRENT is missing".
- [ ] **Step 6: Commit.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "feat(db): the manifest decides which files are live"
  ```

---

### Task 7: Experiment, chapter 05, interview notes, README

**Files:**
- Create: `examples/manifest_demo.rs`, `docs/learn/05-manifest-and-versions.md`, `docs/interview/05-manifest-and-versions.md`
- Modify: `README.md`, `docs/learn/04-bloom-and-flush.md` ("Changed in milestone 5" notes in §3.6, §3.8 and §5)

- [ ] **Step 1: Write `examples/manifest_demo.rs`.**
  - **Part 1.** On a tempdir with `OsFs`: open, write, flush 3 times, and print each manifest edit through `Display`. Reopen, and print the new manifest's snapshot edit, the old manifest gone, and `CURRENT`'s contents.
  - **Part 2: walking the commit point.** On `SimFs`, for every step `n` of one flush:
    1. Run `kill_after(n)`, the flush, and `crash`.
    2. Print the directory before reopening, which files the reopen deleted, and whether the flushed data came back from the table or from the log.
    3. Mark the step where the manifest sync happens ("commit point").
  - Run: `cargo run --release --example manifest_demo`. Expected: steps before the commit point recover from the log and delete the orphan table; steps after it recover from the table and delete the old log.
- [ ] **Step 2: Write chapter 05.** Use the standard sections. Cover:
  - why metadata must change atomically, and what a directory can't do (replace five files with three);
  - the manifest as a log of edits, and why it reuses the WAL format;
  - `CURRENT` and atomic rename, including why the directory sync comes *before* the rename;
  - the commit point, and orphans versus leftovers;
  - `log_number` versus M4's skip invariant;
  - versions and reference-held files, with honesty about open descriptors on Unix versus Windows and lazily opened files;
  - the stricter `SimFs` rename, and the bug class it catches;
  - the new-database rule and why M4 directories are refused;
  - file-number reuse;
  - real numbers from the experiment;
  - the deviations table, each with the milestone that fixes it.
- [ ] **Step 3: Write the interview notes.** 8 Q&As in the established format. Topics:
  - what a manifest is and why an LSM needs one
  - how `CURRENT` is swapped atomically
  - the commit point of a flush
  - versions and safe file deletion
  - why a new manifest at every open
  - recovering when the manifest and the directory disagree
  - LevelDB `MANIFEST` versus RocksDB `MANIFEST` with rotation versus a metadata database
  - testing crash safety of metadata
- [ ] **Step 4: Update `README.md`** (status: milestone 5, plus the `manifest_demo` command) and add chapter 04's notes.
- [ ] **Step 5: Commit and push.**
  ```bash
  cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --all-targets && \
  git add -A && git commit -m "docs: chapter 05 manifest and versions, manifest experiment" && git push
  ```
  Expected: CI is green on ubuntu-latest, macos-latest and msrv 1.89.
- [ ] **Step 6: Stop.** Ask the user for questions on chapter 05 before planning milestone 6.
