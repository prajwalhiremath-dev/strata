# Chapter 06: Iterators, the k-way merge, and reading across levels

> **Goal of this chapter:** understand how an LSM engine reads a range of keys out of many sorted sources at once without loading them into memory, how it shows one consistent moment in time while writes and flushes keep going, and how a point lookup finds the single table that can hold a key once levels stop overlapping.
>
> **Code:** [`src/iter/mod.rs`](../../src/iter/mod.rs) (the cursor trait) · [`src/iter/mem.rs`](../../src/iter/mem.rs) (`MemIter`) · [`src/iter/merge.rs`](../../src/iter/merge.rs) (`MergingIter`) · [`src/iter/level.rs`](../../src/iter/level.rs) (`LevelIter`) · [`src/iter/db.rs`](../../src/iter/db.rs) (`DbIter`) · [`src/sstable/table.rs`](../../src/sstable/table.rs) (`TableIter<T>`) · [`src/version/set.rs`](../../src/version/set.rs) (`Version::get`) · [`src/version/state.rs`](../../src/version/state.rs) (the level invariant) · [`tests/iter.rs`](../../tests/iter.rs) · [`examples/scan_demo.rs`](../../examples/scan_demo.rs)

---

## 1. What it is

```rust
use std::ops::Bound::{Included, Unbounded};

let mut it = db.iter(Included(b"user:"), Unbounded)?;
db.put(b"user:9", b"later")?;          // after the iterator: not seen
for row in it {
    let (key, value) = row?;           // one row at a time
}
```

`Db::iter` returns a `DbIter`, an ordinary Rust `Iterator` of `Result<(key, value)>`. Underneath, it's a stack of four kinds of cursor:

```text
                       DbIter              user rows: snapshot, newest per key, no tombstones
                          │
                     MergingIter           one sorted stream of every version
        ┌──────────┬──────┴─────┬──────────────┬──────────────┐
     MemIter    MemIter    TableIter …     LevelIter      LevelIter
      (mem)      (imm)    (one per L0       (L1: one      (L2: one
                            table)       table at a time) table at a time)
```

- **Each source has a cursor** over its internal entries (every version and every tombstone), in internal-key order.
- **The merging cursor** always steps whichever child has the smallest current key, so its output is the sorted union of every source.
- **`DbIter`** turns that stream of versions into rows: for each user key, the newest version its snapshot can see decides, a tombstone means no row, and older versions are skipped.

`scan` still returns a `Vec`, but it's now just `iter(..)?.collect()`.

---

## 2. Why it's built this way

### Why not collect and merge (what milestone 4 did)

Milestone 4's `scan` asked every source for its rows in the range, put them all in a `BTreeMap`, and returned the result. That's correct, and fine for small ranges. But a scan of a million rows holds a million rows in memory before returning the first, and a caller that wants only the first ten still pays for all of them. A streaming iterator holds **one entry per source**, and the first row arrives after one seek per source.

### Why cursors and not Rust `Iterator`s inside

The internal interface is a **cursor**: `valid`, `key`, `value`, `seek_to_first`, `seek`, `next`.

- **`key` and `value` borrow from the cursor.** A table cursor's key lives in its decoded block. Rust's `Iterator::next` has to return an owned item (or one borrowing something that outlives the iterator), which would mean a copy at every layer of the stack. The cursor copies once, at the top, when `DbIter` builds a row.
- **Moving can fail.** Reading the next block can hit a bad checksum. Every `seek*` and `next` returns `Result`, so an error surfaces exactly where it happens.
- **`seek` is a first-class operation.** A range scan starts with one seek per source. A table answers it with its index (one block read), not by walking from the start.

Only the top layer, `DbIter`, is a Rust `Iterator`, because that's what users want: `for row in db.iter(..)?`, `.take(10)`, `.collect()`.

---

## 3. How ours works

### 3.1 The cursor trait

```rust
pub(crate) trait InternalIterator: Send {
    fn valid(&self) -> bool;
    fn key(&self) -> &[u8];             // an encoded internal key; only when valid()
    fn value(&self) -> &[u8];
    fn seek_to_first(&mut self) -> Result<()>;
    fn seek(&mut self, target: &[u8]) -> Result<()>;  // first entry >= target
    fn next(&mut self) -> Result<()>;   // a no-op when not valid
}
```

Two rules make it easy to compose:
- **A new cursor isn't valid** until it's positioned, so building a stack of them reads nothing.
- **After an `Err`, the position is unspecified.** Callers stop. No layer has to promise to recover from a half-done move.

`Send` is part of the trait, so a `Box<dyn InternalIterator>` (and so a `DbIter`) can move to another thread.

### 3.2 The memtable cursor re-seeks on every step

The memtable is a `BTreeMap` behind a read-write lock (chapter 01). A cursor that borrowed the map would have to hold the read lock for the whole scan, and a scan of a million rows would block every writer until it finished.

`MemIter` holds an `Arc<Memtable>` and a **copy of its current entry**. Each `next` takes the read lock, finds the first entry after that copy, copies it, and lets go:

```rust
fn next(&mut self) -> Result<()> {
    if let Some(cur) = self.current.take() {
        self.land(Bound::Excluded(&cur.key));   // read lock for this one lookup
    }
    Ok(())
}
```

The cost is a tree lookup (O(log n)) and a copy of the key and value for every row. Writers wait at most one lookup. An entry inserted during the scan may show up if it sorts after the cursor (`inserts_during_iteration_do_not_break_it`), but it's always newer than the iterator's snapshot, so `DbIter` hides it (§3.5).

A lock-free skiplist (LevelDB's and RocksDB's memtable) lets a cursor walk the live structure with no lock and no copies. That's the better structure, and much harder to write in safe Rust (chapter 01).

### 3.3 Table cursors that own their table

`TableIter` was `TableIter<'a>`, borrowing a `&'a Table`. A `DbIter` returned from `Db::iter` can't borrow anything inside the database, so it became generic over how it holds the table:

```rust
pub struct TableIter<T: Deref<Target = Table>> { table: T, .. }

table.iter()       // TableIter<&Table>: short-lived, as before
table.iter_arc()   // TableIter<Arc<Table>>: owns a reference; outlives the borrow
```

`TableFile.table` is now an `Arc<Table>`, so a version can hand out cursors that keep their table open on their own (`arc_iter_outlives_borrow`).

### 3.4 The k-way merge

`MergingIter` keeps its children's indices in a **binary min-heap**, ordered by each child's current key with `compare_encoded`:

- **`key`/`value`** are the top child's.
- **`next`** advances the top child, then restores the heap with one `sift_down` from the root: O(log k) for k children. A child that runs out is replaced by the last leaf.
- **`seek` and `seek_to_first`** reposition every child, then rebuild the heap: O(k) after the k seeks.

Two children never hold the same internal key, because every write has its own seqno. Ties are broken by child index anyway, so the output never depends on the heap's history.

The comparison must be `compare_encoded`, never plain byte comparison. An encoded internal key ends in a little-endian trailer with the seqno, and the newest version must come first. Bytewise, `k@7` and `k@5` would sort by the low byte of the trailer, not by seqno. The mutation test for this broke the merge proptest at once (§4).

### 3.5 From versions to rows

`DbIter` reads the merged stream and applies three rules, in this order:

1. **Skip anything newer than the snapshot.** The snapshot is `visible_seqno` at creation.
2. **The first remaining entry for a user key decides it.** Newest first is the internal-key order, so that's the newest visible version. A `Put` is a row; a `Delete` is no row.
3. **Skip every later entry for that key.**

The order matters, and both wrong orders were tried on purpose:
- **Deciding before the snapshot filter** (take the first entry per key, then check its seqno) lets a newer, invisible overwrite hide the visible version. An iterator created before `put(a, 2)` would then return nothing for `a`, instead of `a = 1`.
- **Dropping tombstones before deciding** lets an older `Put` reappear from under a newer `Delete`.

Bounds are on user keys. `Included(k)` seeks to `(k, MAX_SEQNO, Put)`, the smallest internal key for `k`. `Excluded(k)` seeks to `(k, 0, Delete)`, the largest, and marks `k` as already decided so its remaining versions are skipped. Iteration stops at the first user key past `end`. A reversed range is empty without a special case: the first key is already past the end.

### 3.6 A fixed moment in time

An iterator must not change under the caller. `Db::iter` takes its view exactly as `get` does (chapter 04 §3.10): load `visible_seqno` first, then clone the `Arc<ReadState>`. The iterator **keeps that `Arc` for its whole life**, and with it:

- the memtable and `imm` it started with (a flush swaps in a new `ReadState`, but the old one stays alive);
- the `Version`, and so every table in it.

That last point is milestone 5's reference-held deletion doing real work. The version set keeps a `Weak` to every version it installed, and a table is deleted only when no live version names it. An open iterator is exactly the "reader still using an old version" that design was for.

`snapshot_is_fixed_at_creation` creates an iterator, then overwrites `a`, deletes `b`, inserts `bb`, flushes, and puts `d`. The iterator returns exactly `a = 1, b = 1, c = 1`. `iterator_survives_many_flushes` does 20 writes between every row of a 1,000-row scan, over 20,000 writes and several flushes, and gets the original 1,000 rows.

> **Changed in milestone 7:** `read_view` no longer loads the seqno and then the state as two separate steps: it loads both under the state's read lock, because compaction deletes versions and broke the argument behind the old order (chapter 07 §3.7). Iterators now also survive compactions, not just flushes (`iterator_survives_compaction`). `iterator_survives_many_flushes` runs with compaction off, because it counts tables as flushes.

### 3.7 Errors, and closing

- **An error is yielded once, then `None`.** If the cursor fails while moving on from a row, that row has already been returned; the error comes with the next call. `DbIter` steps lazily for this reason: it advances past a row at the start of the next `next`, not right after returning it.
- **Creating the iterator positions every source**, so `Db::iter` itself can fail if, say, the very first block is damaged.
- **After `Db::close`**, the next call yields `Err(Closed)` once, then `None`. The iterator shares the database's `closed` flag.

`fault_mid_scan` corrupts a byte a third of the way into a 5,000-key table. The iterator returns the rows before the damaged block, then one `Corruption`, then `None`, and `scan` returns the error.

### 3.8 Levels 1 and deeper: no overlap

L0 tables are flushed memtables, so their key ranges overlap. Compaction (milestone 7) will merge them into **levels 1 and deeper**, where each level is one sorted run cut into tables:

> In every level ≥ 1, tables are sorted by `smallest` and **don't overlap in internal-key order**: each table's `largest` sorts before the next table's `smallest`.

`ManifestState::apply` enforces this. An edit that breaks it is `Corruption`, so a damaged manifest can't be opened, and `log_and_apply` refuses such an edit before writing it.

"In internal-key order" is deliberate. One user key's versions may be split across two adjacent tables:

```text
table A: a@3  k@9  k@7          table B: k@5  k@2  z@1
                    ▲ largest(A)          ▲ smallest(B)
```

`k@7` sorts before `k@5` (newer first), so A and B don't overlap, even though both hold `k`. Compaction cuts tables at a size limit, and a key with many versions can land on a cut.

### 3.9 Point lookups across levels: the straddling key

`Version::get` searches:

1. **L0, newest first.** Every table is a candidate, but one whose user-key range `[user(smallest), user(largest)]` can't hold the key is skipped without reading anything (`get_l0_range_skip`).
2. **Each deeper level, by binary search.** Find the first table whose `largest` is `>=` the lookup key `(user_key, snapshot, Put)` **in internal-key order**. If the key is below that table's `smallest`, it falls in a gap and the level has nothing. Otherwise that table is the only one to ask.

The trap is in step 2. Searching by **user key** ("the first table whose largest user key is ≥ `k`") picks table A above for every snapshot. At snapshot 6, A has no visible version of `k` (only `k@9` and `k@7`), so the lookup says "not found", and the right answer, `k@5`, sits unread in B.

The lookup key fixes it. `(k, 6, Put)` sorts after `k@7` (= largest of A), so the search moves past A and lands on B. At snapshot 8, `(k, 8, Put)` sorts before `k@7`, so it stops at A and finds `k@7`. `get_straddling_key` checks snapshots 10, 8, 6, 3 and 1, with `k@5` as a value and as a tombstone. Making the search compare user keys fails it.

`LevelIter` uses the same search for `seek` and opens one table at a time: after a seek into table 3, tables 1 and 2 have read no blocks (`level_iter_opens_one_table_at_a_time`). Interestingly, a `LevelIter` that searched by user key would still return the right rows: it would open A, find nothing at or after the target, and move on to B. A's in-memory index rules it out without a block read, so that mutation is undetectable. It's an equivalent mutation, recorded as such.

### 3.10 Read amplification in a scan

A filter answers "is this exact key here?". It can't help a scan. A scan passes over **every internal entry in the range in every source**: each overwritten version, each tombstone, and each value a tombstone hides. `DbIter::entries_examined()` counts them. The experiment (§7) measured, for 100,000 keys:

| case | tables | sources | rows | entries examined | per row |
|---|---|---|---|---|---|
| no overwrites | 3 | 4 | 100,000 | 100,000 | 1.00 |
| each key overwritten twice | 11 | 12 | 100,000 | 300,000 | 3.00 |
| each key overwritten 5 times | 23 | 24 | 100,000 | 600,000 | 6.00 |
| half the keys deleted | 5 | 6 | 50,000 | 150,000 | 3.00 |

The scan time grew with it: 19 ms, 42 ms, 95 ms. Deleting half the keys made the scan return half the rows for **the same** work: each deleted key costs its tombstone and the value under it. Deleted data costs scan time until something removes it.

That something is **compaction** (milestone 7): when it merges tables into a level, it can drop versions no snapshot can see and tombstones with nothing older below them. The merge it will use is this chapter's `MergingIter`.

---

## 4. How we know it works

- **Cursors:**
  - `MemIter` matches `entries()` after random inserts (proptest); seeks before, between and after keys; inserts during iteration; empty.
  - `TableIter<Arc<Table>>` outlives the `Arc` it came from; every older table test runs through `iter()` unchanged.
  - Compile-time checks that `MemIter`, `TableIter<Arc<Table>>`, `Box<dyn InternalIterator>` and `DbIter` are `Send`; `DbIter` is drained on another thread.
- **The merge** (`merge_matches_sorted_union`): up to 8 children, 30 entries each, one user key's versions spread across children, random interleaved `seek`, `seek_to_first` and `next`. After every step the position must equal a lower-bound search over the sorted union. Plus no children, all empty, 200 children, error propagation from `next` and `seek`, and the entry counter.
- **Levels:** overlapping L1 tables rejected (four shapes, plus two in one edit); adjacent and straddling tables allowed; binary search reads only the right table; the straddling key at five snapshots; level order (L0 over L1 over L2, tombstones hide older levels); `LevelIter` walks, seeks, crosses tables and opens one table at a time.
- **The multi-level model** (`multi_level_model`): a random history of up to 200 puts and deletes is split by age into L2, L1, L0 (1–3 tables), `imm` and `mem`, with L1 and L2 cut into tables at random points, which often splits a key's versions. At random snapshots, `get` for every key and `DbIter` with random `Included`/`Excluded`/`Unbounded` bounds must match a `BTreeMap` replay of the history up to that snapshot.
- **The public iterator** (`tests/iter.rs`): bound kinds, reversed and empty ranges, tombstones, newest value; snapshot stability; many flushes during a scan; close; a fault mid-scan and in the first block; the counters.
- **The model test** gains `IterStart` and `IterDrain`: an iterator opened at a random point is drained later, after more writes and flushes, and must equal the model as it was when the iterator opened.
- **A block key shorter than 8 bytes** (only possible in a hostile file with valid checksums) is now `Corruption`, not a panic. The merge compares keys from different sources, which made the old panic reachable from an ordinary scan.
- **Mutation checks**, each made on purpose and then reverted:

  | mutation | caught by |
  |---|---|
  | merge compares keys bytewise | `merge_matches_sorted_union`, `versions_of_one_key_across_children` |
  | merge doesn't re-sift after `next` | `merge_matches_sorted_union`, `many_children` |
  | L1 binary search by user key | `get_straddling_key` |
  | no overlap check | `rejects_overlapping_l1`, `straddling_user_key_is_allowed` |
  | no L0 range skip | `get_l0_range_skip` |
  | `LevelIter::seek` by user key | nothing: an equivalent mutation (§3.9) |
  | `DbIter` decides before the snapshot filter | `snapshot_is_fixed_at_creation`, `iterator_survives_many_flushes`, `multi_level_model`, the model test |
  | `DbIter` drops tombstones before deciding | `iter_matches_scan_semantics`, `multi_level_model`, and four older tests |
  | `DbIter` swallows an error and ends | `fault_mid_scan` |
  | `read_view` loads the state before the seqno | nothing deterministic, as in chapter 04: the race needs a flush to land between two loads |

---

## 5. Alternatives we rejected, and why

- **Keep collecting** (milestone 4). Memory grows with the range, and the first row waits for the last (§2).
- **A linear scan over the children** for the smallest key, instead of a heap. It's O(k) per row instead of O(log k). With 24 sources (§3.10) that's 24 comparisons per row instead of about 5, and L0 can grow far beyond that before compaction catches up.
- **A tournament (loser) tree** instead of a heap. It does one comparison per level on each step instead of up to two, which is why some engines use it. The heap is simpler, and the difference is small next to a block read.
- **Hold the memtable's read lock for the whole scan.** No copies and no re-seeks, but one long scan would block every writer.
- **Binary-search deeper levels by user key.** Wrong when a key straddles two tables (§3.9).
- **Forbid a key's versions from straddling tables** (make compaction cut only between user keys). That makes the search by user key correct, but a key with very many versions would then force one huge table. LevelDB allows the straddle and searches in internal-key order, as strata does.

  > **Changed in milestone 7:** strata's compaction does cut its outputs only between user keys (chapter 07 §3.4). With no user-held snapshots, a merge keeps one version per key, so no key's versions can pile up in one table. Reads and the manifest still allow straddles, and still search in internal-key order.

**Deviations from the original design**, each with the milestone that addresses it:

| deviation | why for now | fixed in |
|---|---|---|
| Iteration is forward only; no reverse scans | nothing in strata's plan needs them yet | not planned |
| No public snapshots; an iterator uses the snapshot from when it was created | the read path supports it; the API comes with group commit | M8 (`Db::snapshot()`) |
| Level 1+ read paths run only in tests | nothing creates those levels until compaction | M7 (compaction): **done**, chapter 07 |
| The memtable cursor re-seeks under the read lock on every step | safe Rust over a `BTreeMap`; no long lock holds | a lock-free memtable, if M10's benchmarks call for it |
| The public `TableIter` type becomes `TableIter<T>`; `scan` still returns a `Vec` | `table.iter()` keeps working; `scan` is a convenience over `iter` | (permanent) |

---

## 6. How real systems do it

- **LevelDB**: the same stack. `MemTableIterator`, a two-level iterator over a table (index → data block), a two-level `LevelFileNumIterator` over a level's files, and `MergingIterator` combining them. Its merge does a linear scan over the children, not a heap. `DBIter` on top applies the snapshot, skips old versions and hides deletions, and also supports `Prev`. Readers hold a `Version` reference while iterating, as here.
- **RocksDB**: a heap-based `MergingIterator`, iterator bounds that let tables skip blocks outside the range, prefix seeks with prefix bloom filters, and pinned iterators that avoid copies. It also counts how many internal entries a scan skips, the same number as `entries_examined`, and reports it as a sign that compaction is falling behind.
- **Pebble** (CockroachDB's Go engine): `levelIter` and a heap-based `mergingIter`. It also merges *range deletions* (one tombstone for a whole key range) into the stream, which makes the "decides a key" rule more complex.

---

## 7. Try it yourself

1. **Run the experiment.**
   ```bash
   cargo run --release --example scan_demo
   ```
   On the same Mac as earlier chapters:
   - Part 1 is the table in §3.10. Entries examined per row were exactly 1, 3 and 6: every key has 1, 3 or 6 versions, all still on disk.
   - Part 2: deleting every other key left 50,000 rows for 150,000 entries examined.
   - Part 3: the first row from `iter()` arrived after **29 µs**. Collecting the whole `scan()` took **24 ms**, about 830 times longer.
2. **Predict Part 1 before running it.** Why does the number of tables grow faster than the number of overwrites? (Each table holds about 1 MiB of entries, and every overwrite round writes 100,000 more.)
3. **Break the straddling key.** In `Version::get`, replace the binary search with `files.partition_point(|t| user_key(&t.meta.largest) < key)`. Run `cargo test --lib get_straddling_key` and read which snapshot fails.
4. **Break the order of the rules** in `DbIter::step`: drop `seqno <= self.snapshot` from the decision. Which test fails first, and what does it return for `a`?
5. **Watch a scan cross a flush.** Start an iterator over a database with a tiny memtable, write in a loop between `next` calls, and list the directory: tables appear, but the iterator's rows don't change.

---

## Check yourself

- Why are the internal cursors not Rust `Iterator`s?
- Why does `MemIter` copy its current entry instead of borrowing it?
- What does one `next` on a `MergingIter` cost for k children, and why?
- Why must the merge compare with `compare_encoded`?
- Name `DbIter`'s three rules in order. What goes wrong if the snapshot filter comes second? If tombstones are dropped first?
- What does an open iterator hold, and what does that stop a flush or compaction from doing?
- Why can't two tables in level 1 overlap, and what exactly does "overlap" mean when one key's versions span two tables?
- Walk through the lookup for `k` at snapshot 6 with tables A and B from §3.9, once by user key and once by internal key.
- Why do deleted keys still cost scan time, and what will remove that cost?
