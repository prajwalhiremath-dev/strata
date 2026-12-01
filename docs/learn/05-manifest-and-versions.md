# Chapter 05: The manifest, `CURRENT`, and versions

> **Goal of this chapter:** understand how a storage engine records *which files make up the database* so that every change to that set happens in one atomic step, how it survives a crash at any point of that change, and how it avoids deleting a file a reader is still using.
>
> **Code:** [`src/version/edit.rs`](../../src/version/edit.rs) (`VersionEdit` and its encoding) · [`src/version/manifest.rs`](../../src/version/manifest.rs) (the manifest, `CURRENT`, obsolete files) · [`src/version/state.rs`](../../src/version/state.rs) (`ManifestState`) · [`src/version/set.rs`](../../src/version/set.rs) (`Version`, `VersionSet`) · [`src/db/recovery.rs`](../../src/db/recovery.rs) (open) · [`src/db/flush.rs`](../../src/db/flush.rs) · [`src/fs/sim.rs`](../../src/fs/sim.rs) (replacing rename) · [`tests/manifest.rs`](../../tests/manifest.rs) · [`examples/manifest_demo.rs`](../../examples/manifest_demo.rs)

---

## 1. What it is

A database directory now looks like this:

```text
000005.sst  000007.sst  000009.sst     tables
000010.log                             the live write-ahead log
MANIFEST-000011                        the manifest: a log of edits
CURRENT                                "MANIFEST-000011\n"
LOCK
```

- **The manifest** is a log of **edits**. Each edit is one change to the set of live files, plus three counters. Here's the one a flush appends, printed by the experiment:

  ```text
  log 6, next 8, last_seq 2000, +L0 #7 (19393 B)
  ```

  It reads as: table 7 joins level 0; logs numbered below 6 are fully in tables; the next unused file number is 8; and everything up to sequence number 2000 is accounted for.
- **`CURRENT`** is one line naming the live manifest.
- **A version** is the result of replaying the manifest: an immutable list of the open tables per level. Reads search one version. Changes build a new one.

Before this milestone, strata decided which tables were live by listing the directory. Now the directory is just storage. A file is live because the manifest says so, and only then.

---

## 2. Why it's built this way

### What a directory can't do

A directory can do one atomic thing: rename one file. Milestone 4 got away with that, because a flush adds exactly one table. But the next step for an LSM tree is **compaction** (milestone 7): read five overlapping tables, write three sorted ones, and **swap the five for the three**. A crash halfway through that swap must not leave both sets live, which would duplicate data, or neither, which would lose it. No sequence of renames and deletes gives you that.

The standard answer is to keep the list of live files somewhere you *can* change atomically. strata, like LevelDB and RocksDB, appends one record to a log: "delete 3, 4, 5, 6, 7; add 12, 13, 14". One record, one checksum, one sync. Either it's in the log after a crash or it isn't.

### Why a log, and why the WAL's format

The live set changes by small deltas, so recording deltas is cheap: 56 bytes per flush in the experiment. A log is also what strata already knows how to write crash-safely. The manifest reuses the write-ahead log's record format from chapter 02 unchanged: 32 KiB blocks, and a CRC on every fragment. Replaying it is "apply every edit, in order, to an empty state".

### Why `CURRENT`

The manifest can't be appended to forever, and strata never appends to a file whose tail might be torn (chapter 02's rule for logs). So each open writes a **new** manifest that starts with a snapshot of everything. Something has to say which manifest is the live one. That's `CURRENT`. Replacing one small file atomically is exactly what rename is good at.

---

## 3. How ours works

### 3.1 The edit, and why every field is tagged

```text
edit = (tag varint32, fields)*
  1  log_number        varint64
  2  next_file_number  varint64
  3  last_sequence     varint64
  4  new file          level, number, file_size, smallest key, largest key
  5  deleted file      level, number
```

Each field carries its own tag. A later milestone can add tag 6 without changing what tags 1–5 mean. That's the lesson of chapter 03's footer: reserving one slot only saved a format change for the feature it was reserved for, and the next one forced version 2. The decoder is strict. An unknown tag, a field cut short, a repeated counter, a level of 7 or more, or `smallest > largest` are all `Corruption`.

### 3.2 Replaying the manifest

Open replays every edit onto an empty **`ManifestState`**: metadata only, with nothing opened yet. A table that one edit added and a later edit deleted is never opened at all, and may already be gone from disk. Each edit is validated as it's applied:
- a table added twice is `Corruption`;
- deleting a table that isn't there is `Corruption`.

After the last edit:
- the three counters must have been set;
- every file number must be below `next_file_number`;
- `last_sequence` must fit in 56 bits;
- `next_file_number` must be at most 2⁴⁸.

A checksum only proves the bytes are the ones that were written, not that they make sense. Only then are the listed tables opened, and each is checked against what the manifest says about it:
- the file must be present;
- its size must match exactly;
- it must hold no seqno past `last_sequence`. This is the footer's `max_seqno` from chapter 04, now a cross-check.

### 3.3 One commit point per change

Every change to the live set has exactly one step that commits it. Before that step, new files are **orphans**: unlisted, so the next open deletes them. After it, the files it replaced are **leftovers**: obsolete, so the next open deletes those instead.

**A flush** (writer lock held):

```text
1. create log N, sync_dir              the new log's name is durable
2. rotate: mem → imm                   writes now go to log N
3. write T.sst, finish (sync), sync_dir
4. append {+L0 T, log N, next, last_seq} to the manifest, sync   ◄── COMMIT
5. install the new version             readers see T, imm goes away
6. delete obsolete files               the old log, among others
```

The experiment kills a flush after every possible number of filesystem calls and pulls the plug:

```text
  n  the flush's new table      the old log                  data came back from
  0  not on disk                000002.log replayed          the log
  …
  9  000005.sst orphan, deleted 000002.log replayed          the log
 10  000005.sst orphan, deleted 000002.log replayed          the log
 11  000005.sst live            000002.log leftover, deleted the table   <- commit point
 12  000005.sst live            000002.log leftover, deleted the table
```

At steps 9 and 10 a complete, valid table is on disk, and the next open deletes it anyway, because nothing lists it. The data comes back from the log instead. One step later the manifest names it, and the old log becomes the redundant copy.

**Why milestone 4's temporary name went away.** In milestone 4 the rename of `T.sst.tmp` to `T.sst` was the commit point: a `.sst` meant "live". Now `.sst` means nothing by itself, so a table is written under its final name. A crash mid-write leaves a truncated, unlisted file that nobody opens. Chapter 04 §5 had rejected that design, rightly for milestone 4, where the directory was the source of truth.

**Step 3's `sync_dir` still matters.** The manifest edit must never become durable while the table's *name* isn't. Mutating that sync away fails `crash_at_every_step_of_flush` even with plain crashes: the reopen finds a listed table missing.

### 3.4 `log_number` replaces the skip invariant

Milestone 4 needed a careful argument (chapter 04 §3.8) to let replay skip entries already in tables. Now the flush's edit says it directly: `log_number = N`, meaning "every log below N is in tables". Open replays only logs numbered N and above. Older logs are leftovers, deleted without being read. If a replayed log ever holds an entry at or below the manifest's `last_sequence`, the logs and the manifest disagree, and open reports `Corruption` instead of guessing which one is right.

### 3.5 Opening, and swapping `CURRENT`

Open does:

1. read `CURRENT` and replay its manifest;
2. open the listed tables;
3. replay logs ≥ `log_number`, and write the result to a table `T`;
4. create a new log `L`;
5. write `MANIFEST-M`, whose single edit is a snapshot of everything (including `L` and `T`), and sync it;
6. point `CURRENT` at `M` ◄── **COMMIT**;
7. delete obsolete files: the old manifest, the old logs, unlisted tables, and `CURRENT.tmp`.

Pointing `CURRENT` at the new manifest takes five steps, and each one is there for a reason:

```text
a. write CURRENT.tmp ("MANIFEST-M\n")
b. sync it            — so the rename can never expose an empty or partial file
c. sync_dir           — so M, L and T are durable BEFORE anything names them
d. rename CURRENT.tmp → CURRENT
e. sync_dir           — so the rename itself is durable
```

- **Step c is milestone 4's lesson again.** Without it, a crash could keep the rename in (d) but lose `MANIFEST-M`'s name, leaving `CURRENT` pointing at nothing. `write_current_crash_points` catches that under reordered crashes.
- **Step e is subtler.** Without it, `write_current` returns success and the open carries on to step 7, deleting the old manifest. Then a crash can undo the rename, and `CURRENT` names a manifest that open itself just deleted.

### 3.6 A simulator that couldn't see the swap

Milestone 4's `SimFs` implemented `rename` onto an existing file by overwriting the target's contents on the spot. Because the name `CURRENT` was already durable, an unsynced replace survived any crash with the **new** contents. That's more forgiving than a real disk.

So milestone 5 started by fixing the simulator (Task 1). An unsynced rename over an existing file now keeps the replaced contents aside until the directory is synced:
- a plain `crash()` restores them;
- `crash_reordered` keeps or undoes the rename as one unit.

To check the fix was needed, I removed step e and ran `write_current_crash_points` twice:

| step e removed | result |
|---|---|
| on milestone 4's `SimFs` | **passes**: the bug is invisible |
| on milestone 5's `SimFs` | fails: "a finished swap survives any crash" |

The first attempt at this check was misleading. The test failed, but at "step 0", inside the test's own *setup*: setting up the first `CURRENT` uses the same `write_current`, so the mutation broke that instead. Only after giving the setup its own `sync_dir` did the test check the replacement it was written for. A mutation test is only evidence once you know *which* assertion failed.

### 3.7 Damage that looks like a torn write

The WAL reader (chapter 02) separates a torn tail from real damage by looking for valid records in **later 32 KiB blocks**. A small manifest is entirely in its first block, so damage to its first edit read as a torn tail. The edits after the damage were dropped, silently. A test written to catch mid-file damage failed during this milestone, and that's how it was found.

The fix relies on something the manifest guarantees and a log doesn't: **it's synced after every edit.** So a crash can only tear its last edit, and a valid record start anywhere after the damage proves the damage is real. `read_manifest` now scans every byte position after the damage for a CRC-valid record start. (A log written with `SyncPolicy::Never` can't use this rule: one unsynced write may hold many records, and a crash can tear an early one but keep a later one.)

That still leaves damage to the **last** edit, which looks exactly like a torn write. If that edit had committed a flush, the old log is already deleted, and the manifest, now missing its last edit, names a log that no longer exists. So open checks one more invariant: **the log the manifest calls current must exist.** Its name is made durable before any edit names it, and it's deleted only after a later edit names a newer one. `damaged_last_edit_of_a_committed_flush_is_corruption` pins this.

*Not fixed:* logs have the same blind spot. With `paranoid_checks`, damage inside a log's last block is still taken for a torn tail. Logs can't use the manifest's rule, so this stays a known limitation.

### 3.8 Versions, and deleting files safely

A `Version` is immutable: per level, a list of `Arc<TableFile>` (an open table plus its manifest entry). The read state from chapter 04 now holds `{mem, imm, version}`. A reader that clones the read state holds that version for as long as it reads.

The `VersionSet` (owned by the writer) keeps a `Weak` reference to every version it ever installed. When it's time to delete obsolete files, the tables that must stay are those in the current version **or in any older version some reader still holds**, meaning any `Weak` that still upgrades. `held_version_keeps_tables_live` checks this end to end:

1. A reader holds a version containing table 2.
2. A newer version drops it.
3. The obsolete-file pass runs and the directory is synced.
4. The reader can still read table 2.
5. Once the reader lets go, the next pass deletes the file.

**How much this matters today.** strata opens every table once and keeps the descriptor open. On Unix, deleting a file a process still has open is harmless: the data stays readable until the last descriptor closes. It matters on Windows, where an open file can't be deleted. It matters for any design that opens files lazily by name, such as a table cache. And `SimFs` takes the strict view: once a deletion is synced, a stale reader's reads fail, so the test would notice. Until compaction (milestone 7), nothing in normal operation deletes a live table, so the mechanism runs only in tests for now.

> **Changed in milestone 6:** readers now hold a version for a long time. A `DbIter` keeps the read state, and so the version, from creation until it's dropped, which is exactly the reader this mechanism protects (chapter 06 §3.6). Versions also gained `get` and `iterators`, and levels 1 and deeper must not overlap: `ManifestState::apply` rejects an edit that would break that (chapter 06 §3.8).

> **Changed in milestone 7:** compaction uses all of this for real. It fills levels 1–6, its manifest edits delete tables (inputs) as well as add them, and reference-held deletion now keeps an open iterator's tables alive while compaction replaces them. The manifest also rotates by size: once it reaches `max_manifest_size` (4 MiB), the next edit starts a new manifest holding one snapshot, with the same `CURRENT` replacement as at open. Chapter 07 §3.5 and §3.8.

### 3.9 A new database, and a lost `CURRENT`

With no `CURRENT`, there are two possibilities:

1. **A new database.** Open writes `MANIFEST-000001` and `CURRENT`, and *nothing else*: no log exists until `CURRENT` is durable.
2. **`CURRENT` was lost** (damage, a careless `rm`), or the directory comes from milestone 4.

The first-open order is what lets open tell them apart. **No `CURRENT` plus any log or table means case 2**, which is `Corruption("CURRENT is missing")`. That's safer than starting an empty database over the user's data. `crash_at_every_step_of_first_open` kills the very first open at every step, with plain and reordered crashes, and the next open must always succeed. Mutating bootstrap to create a log before `CURRENT` fails it.

### 3.10 File numbers are never reused

A crashed open leaves orphans numbered above the old manifest's counter. So the next file number is the larger of the manifest's `next_file_number` and the highest number anywhere in the directory, plus one.

The first version of `file_numbers_never_reused` **passed without that rule**. It skipped every file name that existed before the reopen, and a reused number produces exactly such a name. It now checks the numbers the reopen *chose* (its manifest and its log), and fails without the rule.

---

## 4. How we know it works

- **Edits:**
  - round-trip proptest;
  - exact bytes for two fixed edits;
  - eight kinds of malformed input rejected;
  - arbitrary bytes never panic.
- **Manifest files:**
  - torn tail ignored;
  - damage to any byte of any edit but the last is `Corruption` (every byte position tested);
  - `CURRENT` round-trip and seven malformed contents;
  - `write_current` killed at every step, plain and reordered: `CURRENT` always names a manifest that exists.
- **State and versions:**
  - add, delete, move between levels;
  - rejected edits change nothing;
  - counter bounds;
  - a snapshot replays to the same state;
  - L0 newest first;
  - a failed manifest sync changes nothing;
  - reader-held tables survive deletion passes.
- **The manifest decides** (`tests/manifest.rs`):
  - a valid but unlisted table is ignored and deleted;
  - a listed table that's missing, the wrong size, or newer than the manifest is `Corruption`;
  - a missing `CURRENT`, and a milestone 4 directory, are refused;
  - strays from a crashed first open are cleaned up;
  - a `CURRENT` naming a missing manifest is `Corruption`;
  - mid-manifest damage and a damaged last edit are caught;
  - a torn tail opens;
  - numbers are never reused;
  - a crash at every step of a first-ever open.
- **Crash tests from chapter 04, now stricter:**
  - after a crash at every step of open (plain and reordered) and of a flush, the reopened directory holds **exactly** `CURRENT`, one manifest, one log, and the tables that manifest lists;
  - a stale log below `log_number` is ignored.
- **The model test** runs unchanged, through the manifest: tiny memtables, flushes, reopens, reordered crashes.
- **Mutation checks**, each made on purpose and then reverted:

  | mutation | caught by |
  |---|---|
  | edit decoder skips the level check / allows a repeated counter | `rejects` |
  | no `sync_dir` before the `CURRENT` rename | `write_current_crash_points` |
  | no `sync_dir` after the `CURRENT` rename | `write_current_crash_points`, **only with the corrected `SimFs`** (§3.6) |
  | manifest uses the log's torn-tail rule | `mid_file_damage_is_corruption`, `damage_to_any_edit_but_the_last_is_corruption` |
  | `live_tables` ignores versions readers hold | `held_version_keeps_tables_live` |
  | replay every log, ignoring `log_number` | `stale_log_below_log_number_is_ignored` and three crash tests |
  | flush deletes the old log before its edit is synced | `crash_at_every_step_of_flush`, `failed_flush_poisons`, `write_that_triggers_failed_flush_is_not_applied` |
  | open adopts unlisted tables from the directory | `orphan_table_is_ignored_and_deleted` and three crash tests |
  | `write_table` skips its `sync_dir` | `crash_at_every_step_of_flush` (plain crashes too) |
  | next file number ignores the directory | `file_numbers_never_reused` (after its fix, §3.10), `stray_files_from_a_crashed_first_open_are_cleaned` |
  | bootstrap creates a log before `CURRENT` | `crash_at_every_step_of_first_open` |
  | no "the current log must exist" check | `damaged_last_edit_of_a_committed_flush_is_corruption` |
  | no `max_seqno` cross-check | `listed_table_newer_than_manifest_is_corruption` |
  | no "already covered by the manifest" check in replay | `replay_rejects_entry_covered_by_manifest` |

---

## 5. Alternatives we rejected, and why

- **Keep listing the directory.** It can't express a multi-file swap atomically (§2).
- **One manifest forever, appended across restarts.** After a crash its tail may be torn, and appending after a torn tail hides the new records from the next reader (chapter 02). A fresh manifest per open avoids the question.
- **Rewrite a full snapshot on every change**, with no edits. It's simpler, but every flush would rewrite the whole file list, which grows with the database. Edits stay at 56 bytes.
- **A small embedded database for metadata** (some systems keep it in SQLite, or in the engine itself). That's circular for a storage engine, and it hides exactly what this milestone is about.
- **Untagged, fixed-layout edits.** They're smaller, but adding a field means a new format version (chapter 03's lesson).
- **Starting an empty database when `CURRENT` is missing** (what you'd get by default). It would silently orphan every table.

**Deviations from the original design**, each with the milestone that addresses it:

| deviation | why for now | fixed in |
|---|---|---|
| Tables lose milestone 4's temp-name-then-rename step | the manifest edit is the commit point now | (permanent) |
| Milestone 4's replay-skip invariant is replaced by `log_number` | the manifest says it directly | (permanent) |
| Milestone 4 directories are refused ("CURRENT is missing") | no migration for a learning project's pre-release format | (permanent) |
| The manifest is rotated only at open; each flush adds 56 bytes | edits are rare until compaction | M7 (size-based rotation): **done**, chapter 07 §3.8 |
| Versions have 7 levels but only L0 is used; reference-held deletion runs only in tests | nothing deletes live tables until compaction | M7: **done**, chapter 07 |
| Every live table stays open, one descriptor each | there's no table cache | out of scope |
| Logs keep the last-block blind spot (§3.7) | the manifest's rule doesn't hold for logs | deferred |

---

## 6. How real systems do it

- **LevelDB**: `MANIFEST-NNNNNN` holds `VersionEdit`s in the log format, with tagged fields much like ours, plus a comparator name and compaction pointers. `CURRENT` is written through a temporary file and renamed, the same way as here. By default it starts a new manifest at each open; with `reuse_logs` it can keep appending to the old one. It deletes obsolete files by computing the union of every live version's files.
- **RocksDB**: the same design, with more: `max_manifest_file_size` rotates the manifest during normal operation, and the manifest also records column families, atomic flushes across them, and optionally per-file checksums. By default RocksDB checks each table's size against the manifest at open, as strata now does.
- **Other designs** keep metadata in their own B-tree (WiredTiger's metadata table) or in a separate key-value store. The commit point is always the same idea: one atomic write that switches from the old set to the new one.

---

## 7. Try it yourself

1. **Run the experiment.**
   ```bash
   cargo run --release --example manifest_demo
   ```
   On the same Mac as earlier chapters:
   - Part 1 prints the manifest after three flushes: `log 2, next 4, last_seq 0` (the snapshot), then one `+L0 #… (19393 B)` edit per flush. Each flush grew the manifest by **56 bytes**. The size depends on key length, because every edit stores two whole keys.
   - After a reopen, the new manifest holds a single snapshot edit listing all three tables, and the old manifest is gone.
   - Part 2 is the table in §3.3. Here a flush made 12 filesystem calls, and the 11th, syncing the manifest edit, was the commit point. The count grows with the table's size: each data block is one more append.
2. **Find the commit point yourself.** Before running Part 2, predict from §3.3 which step it is, then count the filesystem calls in `flush_steps`.
3. **Remove step e** (the `sync_dir` after the rename in `write_current`, in `src/version/manifest.rs`). Run `cargo test --lib version::manifest`. Then swap in milestone 4's simulator (`git show 7c8455c:src/fs/sim.rs > src/fs/sim.rs`), run it again, and explain the difference. Restore with `git checkout src/fs/sim.rs src/version/manifest.rs`.
4. **Delete `CURRENT`** from a real database directory and open it. Read the error, then explain why "start a new database" would have been the wrong recovery.
5. **Plant an orphan.** Copy a table to a new number (`cp 000005.sst 000090.sst`), open, and check that it's gone, and that a key you deleted since doesn't come back.

---

## Check yourself

- Why can't a directory listing say which files are live once compaction exists?
- What is a commit point? Name the commit point of a flush, and of an open.
- What's the difference between an orphan and a leftover? Which one is the new table after a crash at step 10 of the flush, and which is the old log at step 11?
- Why does `CURRENT` get a directory sync *before* the rename, and why another one after?
- Why could milestone 5 drop the `.sst.tmp` rename that milestone 4 needed?
- How does `log_number` make milestone 4's skip invariant unnecessary?
- Why can a manifest treat any valid record after damage as proof of corruption, when a log can't?
- How does open notice a lost last edit that committed a flush?
- What does holding an `Arc<Version>` protect a reader from, and when would that matter even on Unix?
- Why is a missing `CURRENT` with logs present an error rather than a new database?
