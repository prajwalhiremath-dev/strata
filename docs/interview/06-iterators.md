# Interview notes 06: iterators, the k-way merge, and reads across levels

Answer each one out loud before reading the model answer.

---

### 1. Design the iterator stack for an LSM engine's range scan.

One cursor per source, a merge, and a filter on top:

- **A cursor per source**, all with the same interface (`valid`, `key`, `value`, `seek`, `seek_to_first`, `next`), over **internal entries**: every version and every tombstone, in internal-key order.
  - the memtable and any immutable memtable;
  - one cursor per L0 table, because L0 tables overlap;
  - one cursor per deeper level, which opens that level's tables one at a time, since they don't overlap.
- **A merging cursor** that always exposes the smallest current key among its children.
- **A user-facing iterator** on top: apply the snapshot, keep the newest visible version per user key, hide tombstones, stop at the end bound.

The internal cursors borrow their current key and value and return `Result` from every move, because moving can read a block and fail. Only the top layer copies into owned rows.

---

### 2. How does the k-way merge work, and what does it cost?

Keep the children in a **min-heap** keyed by each child's current key.

- **The current entry** is the top child's.
- **`next`** advances the top child and sifts it down: O(log k).
- **A seek** repositions all k children and rebuilds the heap: O(k), plus the k seeks themselves, which dominate.

A full scan of n entries costs O(n log k) comparisons. A linear scan over the children is O(n·k). LevelDB does that, which is fine for a handful of children; with dozens of L0 tables the heap wins. A loser tree halves the comparisons per step.

The comparator must be the engine's internal-key order, not bytes. Otherwise the versions of a key come out in the wrong order and the "first version wins" rule breaks.

---

### 3. How does an iterator see a consistent snapshot while writes and flushes continue?

Two parts: a **seqno** and the **set of sources**.

- **The seqno.** Take the last published seqno as the snapshot, and ignore every entry newer than it.
- **The sources.** Hold a reference to the read state the snapshot was taken against: the memtables and the version, and through it, the tables.
  - A flush installs a new read state, but the old memtable stays alive while the iterator holds it.
  - The version keeps its tables from being deleted.

The order of the two loads matters: **seqno first, then sources**. Data only moves from newer sources to older ones, so anything at or below the seqno is in the state you load afterwards. The other order can pair a new seqno with an old state that doesn't contain it.

*Since milestone 7:* once compaction **drops** shadowed versions, "seqno first" isn't enough either. Load both while holding the lock that installing a new state needs, so neither can change in between (interview notes 07, question 7).

A memtable cursor that's allowed to see later inserts is fine, because the snapshot filter hides them.

---

### 4. Why do deleted keys still cost scan time?

A delete in an LSM tree is a **tombstone**: a new entry, not a removal. Until compaction, the scan passes over the tombstone **and** every older version it hides, in every source, only to emit nothing.

strata measured it. With every other key deleted, a scan returned 50,000 rows for 150,000 internal entries examined. Overwrites do the same: with each key overwritten five times, 6 entries were examined per row.

Compaction removes that cost. When it merges tables into a level, it can drop versions no snapshot can see, and a tombstone once nothing older lies below it. A scan that slows down after mass deletes, then speeds up after compaction, is this effect.

---

### 5. How does a point lookup work across L0 and deeper levels?

Search newest data first and stop at the first decision (a value or a tombstone):

1. **The memtables.**
2. **L0, newest table first.** Tables overlap, so each is a candidate, but skip one whose key range can't hold the key. Then the bloom filter rules out most of the rest without a block read.
3. **Each deeper level.** Its tables are sorted and disjoint, so **one binary search** over their key ranges finds the single candidate. Ask only that table.

So the cost is "number of L0 tables + number of levels" candidates, instead of "number of tables". Keeping L0 small is a compaction goal for exactly this reason.

---

### 6. What's the straddling-key bug?

In a level ≥ 1, one user key's versions can be split across two adjacent tables: table A ends with `k@9, k@7`, table B starts with `k@5`. That isn't an overlap in internal-key order, because newer versions sort first.

Suppose the binary search looks for "the first table whose largest **user key** is ≥ `k`". It always picks A. At snapshot 6, A has no visible version of `k`, so the lookup says "not found", while `k@5` sits in B.

The fix: search with the full lookup key `(k, snapshot, Put)` in internal-key order. `(k, 6)` sorts after `k@7`, the largest key in A, so the search lands on B. At snapshot 8 it stops at A and finds `k@7`.

Ways to catch it:
- a named test with exactly this layout, run at several snapshots;
- a model test that cuts levels at random points, which produces straddles constantly.

---

### 7. How do you iterate while writes and flushes continue, without blocking writers?

- **Memtable:** don't hold its lock across the scan. strata's cursor copies its current entry, and each step takes the read lock just long enough to find the next entry. A lock-free skiplist does better: readers walk it while a writer inserts.
- **Flushes:** the iterator holds the old read state, so the memtable being flushed stays readable to it even after the table replaces it.
- **Deletion of files:** the iterator holds a version. The engine deletes a table only when no live version names it.

So a long scan costs writers at most one lookup's worth of lock, and costs disk space only for the files it keeps alive.

---

### 8. What is read amplification, and what reduces it?

**Read amplification** is the work a read does beyond the data it returns: tables probed for a point lookup, and internal entries passed over per row in a scan.

What drives it up:
- **Overlapping tables (L0).** Every table is a candidate.
- **Old versions and tombstones.** A scan passes over every one.
- **Many levels.** One candidate per level.

What brings it down:
- **Compaction.** It merges L0 into disjoint levels and drops dead versions and tombstones. It's the real fix, paid for in write amplification.
- **Bloom filters.** They cut point-lookup probes, but don't help scans.
- **A block cache.** Cheaper repeat reads; the same work counted in memory.
- **Range bounds pushed into tables, and prefix filters.** They skip blocks a scan can't need.

The whole LSM tuning space is the trade between write amplification (compact more), read amplification (compact more), and space amplification (keep dead data longer).
