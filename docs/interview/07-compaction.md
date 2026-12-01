# Interview notes 07: compaction

Answer each one out loud before reading the model answer.

---

### 1. Leveled vs tiered compaction: what's the difference, and when do you pick each?

**Leveled** (LevelDB, RocksDB's default):
- L0 holds flushed tables, which overlap.
- Every deeper level is **one** sorted run of non-overlapping tables, about 10× the size of the level above.
- When a level is over its target, part of it is merged into the overlapping part of the next level.

**Tiered** / size-tiered (Cassandra's default, RocksDB "universal"):
- Each tier holds **several** runs of similar size.
- When a tier has enough runs, they're merged into one bigger run in the next tier.

The trade-off:

| | leveled | tiered |
|---|---|---|
| write amplification | high (each byte rewritten up to ~multiplier times per level) | low (about once per tier) |
| read amplification | low (one table per level) | higher (one per run) |
| space amplification | low (~1.1×) | higher (stale versions linger; a merge can need 2× space) |

Pick **leveled** for read-heavy or space-sensitive workloads, such as a user database. Pick **tiered** for write-heavy ingestion where reads are rarer or mostly recent: logs, metrics, time series.

---

### 2. Estimate write amplification for leveled compaction.

- **Every byte is written once to the log and once by the flush.**
- **Then once per level it moves into.** Each time, it's merged with the overlapping data already in that level. With a multiplier of 10, the next level holds up to 10× as much in the same key range, so pushing one byte down rewrites up to about 10 bytes.
- **So write amplification is up to about `multiplier × number of levels`.** With 5–6 levels that's roughly 10–30 in steady state, plus the log.

strata measured about **3** in a short run (200,000 keys written twice), against **1.03** with compaction off. The tree was still filling, so few bytes had been pushed through every level yet.

What lowers it:
- a smaller multiplier per level (but then there are more levels);
- tiered compaction;
- trivial moves (a table with no overlap below just changes level);
- picking the table with the least overlap to compact next.

---

### 3. When can compaction drop a tombstone?

Only when **both** hold:
1. **No reader can need the tombstone itself:** its seqno is ≤ the oldest snapshot any reader could use.
2. **Nothing older can exist below:** no level deeper than the output level holds a table whose key range contains the key. Otherwise the older version there would become visible again.

There's also a subtle rule. After dropping a tombstone, older versions of the same key **in the same merge** must still be treated as shadowed, and dropped too. If the merge "forgets" the dropped tombstone, the next older `Put` for that key looks like the newest version and is kept. The deleted key comes back to life.

strata pins this with a named test (`k@9 Delete, k@5 Put, k@2 Put` → nothing survives), a proptest against a model, and a mutation check.

---

### 4. How does compaction interact with snapshots?

A snapshot at seqno `s` must keep seeing the newest version `≤ s` of every key. So compaction can't simply keep "the newest version".

- For each user key, walking versions newest first, compaction drops a version only when a newer one is **at or below the oldest live snapshot**. Every reader stops at that newer version.
- **Versions newer than the oldest snapshot are kept**, so each live snapshot still finds its own version.
- Tombstones need the same condition, plus the base-level check.

So long-lived snapshots cost space: they pin old versions until they're released.

In strata today there are no user-held snapshots, so the "oldest snapshot" is the newest seqno at the moment of the compaction. Open iterators don't need protection: they read their own old version's tables, which compaction never modifies. M8 adds `Db::snapshot()`, and the drop rule already takes the oldest snapshot as a parameter.

---

### 5. How do you choose a compaction's inputs?

1. **Score each level:** L0 by **file count** (each L0 table is searched separately, however small), deeper levels by bytes ÷ target. Compact the highest score ≥ 1.
2. **Source tables:**
   - from **L0, take all of it**, or at least every L0 table overlapping the one you pick. An older overlapping L0 table left behind would sit above newer data that moved down.
   - from a **deeper level, take one table**, round-robin from where the last compaction stopped, so the whole level gets compacted over time.
3. **Grow the sources across straddling keys.** If one user key's versions span two adjacent tables (allowed when ordering by internal key), take both. Otherwise older versions stay above newer ones, and reads return stale data.
4. **Target tables:** every table in the next level whose **user-key** range overlaps the sources'. That includes a table starting with an *older* version of the sources' last key, even though it doesn't overlap in internal-key order. Grow these across straddles too. A tombstone in the merge could otherwise be dropped while an older version stays behind.
5. **Trivial move:** one source table and no overlap below means just change its level in the manifest, without rewriting anything.

---

### 6. How do you make compaction crash-safe?

Treat it like any other change to the file set: new files first, one atomic metadata commit, cleanup last.

1. Write the output tables, sync each, then **sync the directory**, so their names are durable.
2. Append **one** manifest edit, "delete these inputs, add these outputs", and sync it. **That's the commit point.**
3. Install the new version in memory.
4. Delete the input files that no reader's version still references.

- **A crash before step 2:** the outputs are orphans, and the next open deletes them.
- **A crash after step 2:** the inputs are orphans, deleted the same way.
- **Without the directory sync in step 1,** a crash could keep the manifest edit but lose an output's name, and the database would reference a missing file.

strata tests this by killing the process at every filesystem call of a compaction, then simulating power loss four ways (including reordered directory changes), and reopening.

---

### 7. Why can adding compaction break a reader that worked before?

Before compaction, data only **moved**: from the memtable, to an immutable memtable, to a table. A reader could load "the newest published seqno" and then, separately, "the current set of sources". Any entry at or below that seqno was still somewhere in the sources it loaded.

Compaction **deletes** versions: it drops `k@5` once `k@9` exists. Now there's a race:
1. A reader loads snapshot 8.
2. A writer puts `k@9`, flushes, and compaction drops `k@5`.
3. The reader loads the new state. `k@9` is invisible at 8 and `k@5` is gone, so it answers "not found" for a key that always existed.

The fix is to take the seqno and the state **atomically with respect to state changes**. strata loads both while holding the state's read lock, which installing a new version needs exclusively. Compaction itself runs where every assigned seqno is already published, so any snapshot paired with its new state is high enough. strata's stress test caught the old order in 10 of 10 runs.

---

### 8. What happens to write latency when compaction can't keep up, or runs inline?

- **Inline** (strata in M7): the unlucky write that fills the memtable pays for the flush *and* every compaction it triggers. The median write didn't change (about 3.5 µs), but the slowest took **over a second**, against 76 ms with compaction off.
- **In the background** (real engines, strata from M8): writes don't wait for compaction directly. But if writes arrive faster than compaction can merge, L0 fills up, and reads slow down (more L0 tables per lookup) and space grows.
- So engines apply **back-pressure**: LevelDB sleeps 1 ms per write once L0 has 8 files and stops writes at 12; RocksDB has similar triggers on L0 files and pending compaction bytes.

Gradually slowing writers keeps latency smooth instead of letting the tree grow without bound or making one write pay for everything. The tuning knobs:
- more compaction threads (or subcompactions);
- larger memtables (fewer, larger flushes);
- tiered compaction (fewer rewrites);
- the slowdown and stop triggers themselves.
