# Chapter 07: Leveled compaction

> **Goal of this chapter:** understand why an LSM engine must keep merging its own files, what that costs (write amplification) and what it buys back (read and space amplification), how strata chooses what to merge, which entries a merge may throw away, and how a merge commits without losing data in a crash or breaking a reader that's in the middle of a lookup.
>
> **Code:** [`src/compaction/pick.rs`](../../src/compaction/pick.rs) (scores, choosing inputs) · [`src/compaction/run.rs`](../../src/compaction/run.rs) (`DropRule`, writing outputs) · [`src/db/compact.rs`](../../src/db/compact.rs) (committing) · [`src/db/mod.rs`](../../src/db/mod.rs) (`read_view`, `compact`, `stats`) · [`src/version/set.rs`](../../src/version/set.rs) (manifest rotation) · [`src/options.rs`](../../src/options.rs) (`CompactionOptions`) · [`tests/compaction.rs`](../../tests/compaction.rs) · [`examples/compaction_demo.rs`](../../examples/compaction_demo.rs)

---

## 1. What it is

Chapter 06 ended with a problem. With every key overwritten five times, a full scan passed over **6 internal entries for every row it returned**, across 23 L0 tables, and the files on disk were 6 times larger than the live data. Nothing ever removed an old version or a tombstone, so every flush made reads and disk usage worse.

**Compaction** is the background housekeeping that fixes this. It picks some tables, merge-sorts them (with chapter 06's `MergingIter`), throws away entries no reader can ever see, and writes the survivors as new tables one level down. Then it swaps the old tables for the new ones in one manifest edit.

```text
          before                                after one L0 → L1 compaction
  L0  [a..m] [c..z] [b..k]   (overlapping)     L0  (empty)
  L1  [a..f] [g..p] [q..z]   (one sorted run)  L1  [a..e] [f..j] [k..p] [q..z]   (still one sorted run,
                                                                                  old versions gone)
```

Leveled compaction keeps the tree in this shape:

- **L0** holds freshly flushed tables, which overlap each other.
- **Every deeper level** is one sorted run of non-overlapping tables, about `level_multiplier` (10) times larger than the level above.
- When a level grows past its target, part of it is merged into the next level down.

```rust
let db = Db::open("data", Options::default())?;   // compaction is on by default
// ... writes; each flush may trigger compactions ...
let s = db.stats();
println!("tables per level: {:?}", s.levels.map(|l| l.tables));
println!("bytes rewritten by compaction: {}", s.compaction_bytes_written);
db.compact()?;   // merge everything into one level, now
```

---

## 2. Why it's built this way

### The three amplifications

Every LSM design trades three costs against each other:

- **Write amplification:** bytes written to disk for every byte the user writes. The log and the flush write each byte once. Every compaction that rewrites it adds another.
- **Read amplification:** work a read does beyond the data it returns: tables probed for a lookup, entries passed over in a scan (chapter 06).
- **Space amplification:** bytes on disk for every byte of live data. Old versions and tombstones take space until something removes them.

With no compaction, write amplification is minimal (about 1) and read and space amplification grow without limit. Compaction spends writes to buy the other two back. The only question is how many writes, and when.

### Leveled vs tiered

There are two families of compaction:

| | leveled (LevelDB, RocksDB's default, strata) | tiered / size-tiered (Cassandra's STCS, RocksDB's "universal") |
|---|---|---|
| shape | each level is **one** sorted run, ~10× the level above | each tier holds **several** runs of similar size; when there are enough, they merge into one run in the next tier |
| a byte is rewritten | about once per level *for each* overlapping table below it: up to ~`multiplier` times per level | about once per tier |
| write amplification | **high** (often 10–30 in steady state) | **low** |
| read amplification | **low**: one table per level | **higher**: one per run, several runs per tier |
| space amplification | **low** (~1.1×): at most one level's worth of stale data | **higher**: a merge can briefly need 2× the space, and stale versions sit in older runs longer |

strata uses **leveled** compaction because its readers come first in this project: point lookups should touch at most one table per level, and the design's goal is to explain the shape most engines and most interview questions start from. Tiered compaction is the right choice for write-heavy workloads that can afford slower reads; §5 and the interview notes compare them further.

### Why it runs inline for now

The spec puts compaction on a background thread. In this milestone it runs **on the thread that flushed**, right after the flush, with the writer lock held: a write that fills the memtable waits for the flush *and* for the compactions it triggers. That keeps every step deterministic and testable, crash by crash, before threads enter. The cost is real, and §3.10 measures it: the slowest write takes over a second. Milestone 8 moves flushes and compactions to background threads, together with group commit, because they need the same machinery (a work queue, and versions that change while a compaction runs).

---

## 3. How ours works

### 3.1 Levels, targets and scores

[`CompactionOptions`](../../src/options.rs) sets the shape:

| option | default | meaning |
|---|---|---|
| `l0_trigger` | 4 | L0's score is its table count ÷ this |
| `level1_size` | 10 MiB | L1's target size |
| `level_multiplier` | 10 | each deeper level's target is this × the one above: L2 100 MiB, L3 1 GiB, … |
| `table_target_size` | 2 MiB | compaction cuts its outputs at about this size |
| `auto` | true | compact after flushes; `Db::compact()` works either way |

After every flush, each level gets a **score** ([`score`](../../src/compaction/pick.rs)):

- **L0: tables ÷ `l0_trigger`.** L0 is scored by *count*, not bytes, because its cost is per table: every L0 table is a candidate for every lookup (chapter 06 §3.8), however small it is.
- **L1–L5: bytes ÷ target.**
- **L6, the last level, has no score.** It can't be a source, because there's nowhere below it to go.

The level with the highest score ≥ 1 is compacted; on a tie, the lower level, since its data is newer and its tables more often read. Then the scores are recomputed, and this repeats until every score is below 1. A compaction only moves data down, and the last level never moves, so the loop ends.

### 3.2 Choosing the inputs

A compaction from level *n* takes some tables of *n* (the **sources**) and every table of *n+1* they overlap (the **targets**). The outputs replace all of them at *n+1*.

**From L0, take every table.** L0 tables overlap, and an older L0 table can hold an older version of a key that a newer one also holds. If only the newer table moved down, the older version would stay in L0, which every read searches *before* L1, and reads would return stale data. Taking all of L0 makes that impossible. (LevelDB takes one L0 table plus every L0 table that overlaps it, which is the same rule with more bookkeeping.)

**From a deeper level, take one table, round-robin.** Each level remembers a **pointer**: the largest key of its last compaction. The next compaction starts from the first table after it, wrapping to the start. Over time every part of the level gets compacted, rather than the same hot range again and again. The pointers live in memory and reset at open.

**Grow the sources to keep straddling keys whole.** Chapter 06 §3.9 showed that one user key's versions may span two adjacent tables: A ends with `k@9, k@7` and B starts with `k@5`. Suppose compaction moved only A down:

```text
  L1   A = [... k@9 k@7]  B = [k@5 ...]        move A down        L1  B = [k@5 ...]
  L2   (nothing for k)                       ───────────────▶     L2  [... k@9 k@7]
```

Now the *older* `k@5` sits *above* the newer versions. A lookup at the latest snapshot searches L1 first, finds `k@5`, and stops: stale data. So [`pick`](../../src/compaction/pick.rs) grows the sources while a neighbour shares a boundary user key, and A and B always move together (`pick_expands_straddling_source`).

**Targets: overlap by user key, and grow them too.** The targets are every table in *n+1* whose **user-key** range `[user(smallest), user(largest)]` overlaps the sources'. In internal-key order, a source ending at `k@5` does *not* overlap a target starting at `k@3` (`k@5` sorts first). Yet that target holds an older version of `k`, and §3.3 explains why leaving it out could bring a deleted key back (`target_overlap_is_by_user_key`). The targets are then grown to straddling neighbours, for the same reason as the sources (`target_expands_straddling_neighbour`, found by this milestone's final review).

**A trivial move.** If the sources are one table at level ≥ 1 and nothing overlaps it below, there's nothing to merge: the manifest edit just moves the file down a level under the same number, with no bytes rewritten (`trivial_move_rewrites_nothing`). Sequential inserts make this common: new keys sort after everything already in the next level. An L0 source is always rewritten, because L0 is where overlapping tables become one sorted run.

### 3.3 The drop rule: what a merge may throw away

The merge streams the inputs in internal-key order, so each user key's versions arrive newest first. [`DropRule`](../../src/compaction/run.rs) decides each entry using one number, **`smallest_snapshot`**: no reader will ever look at the database with an older snapshot.

1. **Shadowed versions.** Drop an entry when an earlier (newer) entry for the same user key has `seqno ≤ smallest_snapshot`. Every reader's snapshot is at least that, so every reader stops at the newer entry and never reaches this one.
2. **Tombstones.** Drop a `Delete` with `seqno ≤ smallest_snapshot` *when no deeper level can hold the key*. A tombstone exists to hide older versions; if none can exist below the output level, it hides nothing. [`Version::is_base_level_for`](../../src/version/set.rs) checks every table below the output level for a user-key range that contains the key.
3. **A dropped tombstone still counts as the newer entry for rule 1.**

Rule 3 is the classic bug. Take `k@9 Delete, k@5 Put, k@2 Put`, nothing deeper, `smallest_snapshot = 10`:

```text
  k@9 Delete   → dropped by rule 2 (nothing deeper)
  k@5 Put      → rule 1: is there a newer entry ≤ 10?
                   with rule 3:    yes, k@9 → dropped.  Result: k is deleted. ✓
                   without rule 3: "no newer entry kept" → kept.  Result: k = the old value. ✗
```

The deleted key comes back to life. `dropped_tombstone_hides_older_versions` pins it, and the mutation that forgets rule 3 is caught (§4).

The same resurrection is why targets overlap **by user key** (§3.2). If a target holding `k@3` were left behind, the compaction above it could drop a tombstone `k@5` as "base level" (the check only looks *deeper*), and `k@3` would reappear.

**What's `smallest_snapshot` in strata?** For now, the writer's `last_seqno`. Compaction runs under the writer lock, where every assigned seqno is already published, so every reader from now on uses a snapshot at least that high. Open iterators are older, but they read their *own* version's tables, which compaction never changes (§3.5). In milestone 8, `Db::snapshot()` lets a user hold an old snapshot for as long as they like. Then `smallest_snapshot` becomes the oldest live snapshot, and compaction keeps one version at or below each one. That's why `DropRule` takes the number as a parameter.

### 3.4 Cutting the outputs

The survivors are written to new tables ([`write_outputs`](../../src/compaction/run.rs)). An output is closed once its [`TableBuilder::estimated_size`](../../src/sstable/builder.rs) reaches `table_target_size` **and** the next entry starts a new user key. So a user key's versions never span two outputs (`outputs_split_only_between_user_keys`), and compaction never *creates* the straddles of §3.2. Reads and picking still handle them, because the manifest allows them.

Chapter 06 §5 rejected forbidding straddles, because a key with very many versions would force one huge table. That's still true in general. Here it's cheap: with `smallest_snapshot` at the newest seqno, a merge keeps at most one version per key (plus a few newer than a snapshot, from M8 on), so no key's versions pile up in one output.

If nothing survives (all tombstones, at the bottom), no table is written at all.

### 3.5 Committing

[`run_compaction`](../../src/db/compact.rs) uses the same commit order as a flush (chapter 05):

1. **Write the outputs.** Each table's `finish` syncs its contents. Then **sync the directory**, so the outputs' *names* are durable too.
2. **Append one manifest edit and sync it:** "delete these inputs from levels *n* and *n+1*, add these outputs to *n+1*". **This is the commit point.**
3. **Install the new version** in a new read state, keeping the memtables.
4. **Delete obsolete files**: inputs no version still names.

A crash before step 2 leaves the outputs as orphans, which the next open deletes. A crash after it leaves the inputs as orphans, deleted the same way. The directory sync in step 1 is what stops a crash from keeping the edit but losing a file it names. `crash_at_every_step_of_a_compaction` kills the process at every filesystem call of a compaction, crashes four different ways (including reordered directory changes), and reopens. Removing that sync makes it fail.

**Readers keep their files.** Step 4 deletes a table only when no version a reader still holds names it (chapter 05). Chapter 06's iterators hold their version for their whole life, so a long scan keeps reading its tables while compaction replaces them (`iterator_survives_compaction`).

**A bug the tests caught: holding a version by accident.** The first version of this code never deleted the inputs until a *later* flush. `run_compaction` kept its own `Arc` of the old version alive through step 4, and so did a temporary in the `while let` that picked compactions:

```rust
// The temporary from `current()` lives until the end of the loop body,
// so the old version is "held by a reader" during the whole compaction.
while let Some(c) = pick(&w.versions.current(), ..) { run_compaction(..)?; }
```

Rust keeps temporaries in a `while let` (or `if let`) condition alive for the whole body. The fix binds the pick in its own statement first. Two tests that count `.sst` files on disk against the version caught it.

### 3.6 When a compaction fails

A compaction can fail: a disk error, or a corrupt block in an input table.

- **Before the commit point**, nothing has changed. The outputs written so far are removed, the error is returned to the call that ran the compaction (the write whose flush triggered it, `Db::flush` or `Db::compact`), and **the database is not poisoned**. A write that gets the error was neither logged nor applied, the same rule as a failed flush in chapter 04 (`failed_compaction_does_not_poison`, `failed_compaction_removes_its_outputs`).
- **At or after the commit point**, poison, as a failed flush does: the manifest may end in a partial record, and the files may no longer match the version (`failed_manifest_append_poisons`).

Why not poison on every failure? A corrupt input table would then make the database unwritable, and reopening wouldn't help: the first flush would compact again, hit the same block, and poison again. Instead, the corruption is reported every time something reads that block, and writes that don't trigger a compaction keep working.

### 3.7 The read race compaction creates

Chapter 04 §3.10 argued that a reader must load the **seqno first**, then the read state, because "entries only move from newer sources to older ones". Compaction breaks that argument: it **deletes** versions. Here's the race with the old code:

```text
  reader                         writer
  ──────                         ──────
  snapshot = 8
                                 put k@9 (k@5 is in L1)
                                 flush; compaction merges L0 and L1,
                                 drops k@5 (shadowed by k@9 ≤ last_seqno)
                                 install the new version
  state = new version
  get(k) at 8: k@9 invisible, k@5 gone → "not found"   ✗  (k always existed)
```

The fix ([`read_view`](../../src/db/mod.rs)) takes both under one read guard on the state:

```rust
let guard = self.inner.state.read();
let snapshot = self.inner.visible_seqno.load(Ordering::Acquire);
(snapshot, guard.clone())
```

No flush or compaction can install a state between the two loads, because installing needs the write lock. Any state already installed holds everything at or below the seqno. Compaction dropped only versions shadowed by one at or below its `last_seqno`, which equals the published seqno, so any snapshot taken alongside its new state is at least that high.

`reads_never_miss_during_compaction` runs four reader threads calling `get(k)` while a writer overwrites `k` 20,000 times with sizes small enough to flush and compact constantly. Each reader checks `k` is always there and never goes backwards. With the old `read_view` it failed in **10 out of 10** release runs; with the guard it passed 10 out of 10. A race test is evidence, not proof, but this one is strong evidence.

### 3.8 Manifest rotation

Every compaction appends an edit to the manifest, so it now grows quickly. Milestone 5 rotated it only at open. Now, after an edit is appended, if the manifest is at least `max_manifest_size` (4 MiB) bytes, [`VersionSet::rotate_if_needed`](../../src/version/set.rs):

1. allocates a new file number;
2. writes `MANIFEST-{n}` holding **one** edit, a snapshot of the whole state, and syncs it;
3. points `CURRENT` at it (chapter 05's `write_current`, whose directory sync makes the new manifest's name durable before the rename);
4. appends later edits there.

The old manifest becomes obsolete and is deleted with the other obsolete files. A crash before step 3 leaves the old manifest current and complete. `crash_at_every_step_of_a_rotation` walks every step, and fails if the new manifest's contents aren't synced before `CURRENT` names it.

### 3.9 `compact()` and `stats()`

- **`Db::compact()`** flushes, then merges each non-empty level below the deepest one wholly into the next. All data ends up in one level, with no shadowed versions, and the last step drops the tombstones (nothing is deeper). One subtlety: tables already at the deepest level that nothing above overlaps aren't rewritten, so a tombstone a trivial move carried there can stay.
- **`Db::stats()`** reports tables and bytes per level, plus the bytes written by flushes and by compactions, the bytes compactions read, and the counts of compactions and trivial moves since open. The experiment below is built on it.

### 3.10 The experiment

```bash
cargo run --release --example compaction_demo
```

The numbers are from the same Mac as earlier chapters, while it was also busy with other work, so treat the timings as rough. The counts are exact.

**Part 1: write amplification.** 200,000 keys written in random order with 100-byte values, then all overwritten once (43.1 MiB of user data). For this part the levels are scaled down (L1 = 1 MiB), so 20-odd MiB of live data spans several levels, as gigabytes would at the default sizes.

| compaction | flushed | compaction wrote | write amp | tables per level |
|---|---|---|---|---|
| off | 44.4 MiB | 0 | **1.03** | 13 in L0 |
| multiplier 4 | 44.4 MiB | 95.9 MiB | **3.25** | 1/3/15/65/33 (L0–L4) |
| multiplier 10 | 44.4 MiB | 87.1 MiB | **3.05** | 1/3/39/84 (L0–L3) |

- With compaction off, each byte is written about once (the extra 3% is internal keys, indexes and filters).
- With compaction on, every byte was written about **3 times** in this run, and a smaller multiplier made the tree one level deeper and the amplification higher.
- This run is short, and the tree is still filling up. In a long-running database, every byte eventually passes down through every level, and each step into a level rewrites it along with the overlapping data already there: up to about `multiplier` times per level in the worst case. That's where the commonly quoted 10–30 comes from.

**Part 2: read and space amplification**, on chapter 06's workload (100,000 keys, each overwritten 5 times):

| compaction | tables per level | sources | entries examined per row | 10k gets | disk ÷ live data |
|---|---|---|---|---|---|
| off | 23/0 | 24 | **6.00** | 25.7 ms | **6.12** |
| on | 3/2 | 5 | **1.99** | 22.1 ms | **1.86** |
| on, then `compact()` | 0/2 | 2 | **1.00** | 27.3 ms | **1.06** |

- Scans: 6 entries per row became 2 with compaction on, and exactly 1 after `compact()`.
- Space: the files went from 6.1× the live data to 1.06×.
- Point lookups: **no measurable change**, for two reasons. The last round rewrote every key, so a lookup finds the newest version in the newest tables and stops there, before the old ones. And for a table it does have to pass, the bloom filter (chapter 04) usually rules it out without a block read. Compaction's win for point reads shows in the worst cases: a key last written long ago, a key that doesn't exist, or filters turned off.

**Part 3: tombstones.** The same database with every other key deleted:

| | tables per level | entries per row | disk ÷ live data |
|---|---|---|---|
| after the deletes | 2/2 | 3.00 | 2.69 |
| after `compact()` | 0/1 | **1.00** | **1.07** |

The tombstones and the values they hid are gone.

**Part 4: the cost of running inline.** The latency of every put in Part 1:

| compaction | p50 | p99 | p99.99 | max |
|---|---|---|---|---|
| off | 3.6 µs | 30.5 µs | 1.8 ms | **76 ms** |
| multiplier 4 | 3.7 µs | 32.6 µs | 0.6 ms | **1,460 ms** |
| multiplier 10 | 3.4 µs | 7.8 µs | 0.1 ms | **1,242 ms** |

The typical write doesn't change. But the unlucky write that triggers a flush, and then a chain of compactions down several levels, waits for all of them: over a second. That's what moving compaction to a background thread (milestone 8) fixes, and also why real engines **slow down writers gradually** when compaction falls behind, rather than letting one write pay for everything.

---

## 4. How we know it works

- **Picking** (`src/compaction/pick.rs`):
  - targets grow by the multiplier and saturate;
  - nothing to do under the trigger;
  - L0 takes everything plus its overlap;
  - the highest score wins, with a tie going to the lower level;
  - round-robin pointers;
  - straddling sources and straddling targets grow;
  - target overlap is by user key;
  - trivial moves (never from L0);
  - `whole_level`.
- **The drop rule** (`drop_rule_matches_model`, a proptest):
  - random histories of up to 200 puts and deletes, a random `smallest_snapshot`, and a random set of keys that also exist deeper;
  - at a spread of snapshots from `smallest_snapshot` up, every key must resolve the same way in the survivors as in the full history, including keys that fall through to the deeper data.
  - Named cases: a dropped tombstone hides older versions; a tombstone above deeper data is kept; versions newer than `smallest_snapshot` are kept; a malformed key is `Corruption`.
- **Outputs**: cut only between user keys; cut near the target, in order, non-overlapping; nothing written when nothing survives.
- **In the database** (`tests/compaction.rs`):
  - L0 stays under its trigger;
  - levels stay under their targets;
  - `compact()` leaves one level with one entry examined per row;
  - trivial moves keep their file numbers and survive reopen;
  - the levels are the same after reopen;
  - an iterator survives compactions and keeps its files until dropped;
  - crashes at every step of a compaction;
  - failures before the commit point don't poison and remove their outputs, and a failed manifest append does poison;
  - the read race.
- **Manifest rotation** (`tests/manifest.rs`): it rotates by size, with exactly one manifest on disk afterwards; a rotated manifest is one snapshot edit; crashes at every step of a rotation.
- **The model test** runs with tiny levels (256-byte memtable, `l0_trigger` 2, 512-byte L1, multiplier 2) and a `Compact` op. Every flush now compacts, alongside reopens, crashes and open iterators, and the manifest refuses any edit that would make L1+ tables overlap.
- **Mutation checks**, each made on purpose and then reverted:

  | mutation | caught by |
  |---|---|
  | sources not grown to straddling neighbours | `pick_expands_straddling_source` |
  | target overlap by internal key | `target_overlap_is_by_user_key`, `whole_level_takes_everything` |
  | a dropped tombstone doesn't count for the shadow rule | `dropped_tombstone_hides_older_versions`, `drop_rule_matches_model` |
  | tombstones dropped without the base-level check | `tombstone_kept_above_deeper_data`, `drop_rule_matches_model` |
  | outputs cut on size alone | `outputs_split_only_between_user_keys` |
  | no directory sync before the manifest edit | `crash_at_every_step_of_a_compaction` |
  | inputs deleted even when a reader's version holds them | `iterator_survives_compaction` |
  | every compaction failure poisons | `failed_compaction_does_not_poison` |
  | no cleanup of outputs after a failure | `failed_compaction_removes_its_outputs` |
  | `read_view` loads the seqno, then the state, without a guard | `reads_never_miss_during_compaction`, 10 of 10 runs |
  | a new manifest named by `CURRENT` before its contents are synced | `crash_at_every_step_of_a_rotation` |

---

## 5. Alternatives we rejected, and why

- **Tiered (size-tiered / universal) compaction.** Lower write amplification, higher read and space amplification (§2). A good fit for write-heavy workloads; strata's goals put reads first.
- **Taking a subset of L0.** Correct only if every older overlapping L0 table comes along too, which in practice is usually all of them. Taking all of L0 is the same result with one simple rule.
- **Picking the table with the most overlap, or the most tombstones,** instead of round-robin. RocksDB offers several such policies (it calls them compaction priorities). They reduce write amplification or reclaim space faster, at the cost of more bookkeeping. Round-robin is simple and fair.
- **Poisoning on every compaction failure.** One bad block would make the database unwritable forever (§3.6).
- **Loading the seqno, then the state, as before.** Wrong once compaction drops versions (§3.7).
- **Letting outputs split a user key.** Correct, since picking grows the inputs, but it would create straddles for no gain while a merge keeps one version per key (§3.4).

**Deviations from the original design**, each with the milestone that addresses it:

| deviation | why for now | fixed in |
|---|---|---|
| Compaction runs inline, after each flush, on the flushing thread, holding the writer lock | deterministic and testable crash by crash; threads come with group commit | M8 (background flush and compaction) |
| Compaction pointers aren't persisted; they reset at open | a restart only makes one level start again from its first table | not planned (LevelDB records them in the manifest) |
| No grandparent-overlap limit on output size | outputs are cut on size only | not planned (§6) |
| `smallest_snapshot` is the writer's `last_seqno` | there are no public snapshots yet | M8 (`Db::snapshot()`) |
| No write slowdowns or stalls when compaction falls behind | inline compaction can't fall behind; the write waits instead | M8 |

Resolved in this milestone: "L0 grows without bound" (M4); "only L0 is used" and "the manifest is rotated only at open" (M5); "level 1+ read paths run only in tests" (M6).

---

## 6. How real systems do it

- **LevelDB.** The same leveled scheme: 7 levels, L0 scored by file count (trigger 4), L1 at 10 MB, a multiplier of 10, about 2 MB output files. Its picker records a compaction pointer per level in the manifest. It takes one L0 file plus every L0 file that overlaps it. It cuts outputs early when they would overlap too many tables two levels down (the **grandparent** limit), to keep the next compaction small. Its `DoCompactionWork` applies the same drop rule as §3.3, with `smallest_snapshot` coming from the oldest live snapshot. One background thread does all flushes and compactions, and writers are slowed (by 1 ms per write) and then stopped when L0 reaches 8 and 12 files.
- **RocksDB.** Leveled by default, with many refinements:
  - **dynamic level sizes**, computed from the last level's actual size, so space amplification stays near 1.1×;
  - several compaction priorities (oldest data first, most overlap first, …);
  - **subcompactions**, which split one large compaction into key ranges that run in parallel;
  - **universal** (tiered) and **FIFO** compaction styles;
  - write slowdown and stop triggers based on L0 file count and pending compaction bytes.
- **Cassandra.** Size-tiered compaction by default; leveled compaction as an option for read-heavy tables; time-window compaction for time series, where whole old windows can be dropped at once.
- **Pebble** (CockroachDB). Leveled, with RocksDB-style dynamic level sizes, and range tombstones (one tombstone for a whole key range) that compaction must also merge and drop.

---

## 7. Try it yourself

1. **Run the experiment.**
   ```bash
   cargo run --release --example compaction_demo
   ```
   Compare Part 2's "off" row with chapter 06's table: the same workload, the same 6 entries per row.
2. **Change the multiplier.** In Part 1, try `level_multiplier` 2 and 20. Predict, before running, which gives more levels and which gives more bytes written.
3. **Bring a deleted key back.** In `DropRule::keep`, update `last_seqno` only when the entry is kept. Run `cargo test --lib dropped_tombstone_hides_older_versions` and read which key comes back.
4. **Break the read race.** Restore the old `read_view` (seqno, then `state.read().clone()`, with no guard held across both), and run `cargo test --release --test compaction reads_never_miss` a few times.
5. **Watch levels fill.** Open a database with tiny sizes (as `small()` in `tests/compaction.rs`), write in a loop, and print `db.stats().levels` after each flush.

---

## Check yourself

- Name the three amplifications. Which does compaction spend, and which does it buy back?
- Leveled or tiered for a write-heavy log ingestion service? For a read-heavy user database? Why?
- Why is L0 scored by table count and the other levels by bytes?
- Why does a compaction from L0 take every L0 table?
- Walk through what goes wrong if a compaction moves table A (ending `k@9, k@7`) down without its neighbour B (starting `k@5`).
- State the drop rule. Why must a dropped tombstone still count as "a newer entry"?
- Why must target tables be chosen by user-key overlap, not internal-key overlap?
- What is `smallest_snapshot` in strata now, and what will it be once users can hold snapshots?
- Where is a compaction's commit point, and what does a crash just before it leave on disk? Just after it?
- Why doesn't a corrupt input table poison the database?
- Explain the race that made `read_view` change. Why was it safe before compaction existed?
- Why did the slowest write in Part 4 take over a second, and what do real engines do about it?
