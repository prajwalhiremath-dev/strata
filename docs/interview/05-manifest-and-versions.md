# Interview notes 05: the manifest, `CURRENT`, and versions

Answer each one out loud before reading the model answer.

---

### 1. What is a manifest, and why does an LSM engine need one?

It's a log of edits to the set of live files: "add table 12 to L0", "delete tables 3–7", plus counters such as the next file number, the last sequence number, and which logs are already flushed. Replaying it from the start gives the current set of tables per level.

An LSM engine needs it because its file set changes in **multi-file steps**. Compaction replaces several tables with several others, and a crash mid-swap must leave either the old set or the new one. A directory can only rename one file atomically. Appending one checksummed record to a log, then syncing, is atomic for any number of files.

---

### 2. How is `CURRENT` replaced atomically?

Write the new contents to `CURRENT.tmp` and sync it. **Sync the directory.** Rename it over `CURRENT`. **Sync the directory again.**

- **Rename** makes the swap atomic: a reader sees the old name or the new one.
- **Syncing the temp file first** means the rename can't expose an empty file.
- **The directory sync before the rename** makes the new manifest, and everything it names, durable before `CURRENT` can point at it. Otherwise a crash could keep the rename and lose the manifest's name.
- **The directory sync after** makes the rename itself durable before the caller deletes the old manifest.

strata's simulator originally couldn't see a missing final sync. It treated an unsynced rename over an existing file as durable, so it had to be fixed first.

---

### 3. What is the commit point of a flush, and what happens if you crash on either side of it?

The commit point is the moment the manifest edit naming the new table, with `log_number` moved to the new log, is synced.

- **Before it:** the table may be complete on disk, but nothing lists it. The next open deletes it as an orphan and replays the old log.
- **After it:** the table is live, and the old log is a leftover that the next open deletes without reading.

The table's contents and its directory entry are synced *before* the edit. Otherwise the edit could survive while the file it names doesn't.

---

### 4. How do you delete files safely while readers may still be using them?

Make the set of files immutable. A **version** is a fixed list of tables. A change installs a new version; it never edits the old one. Readers hold a reference-counted pointer to the version they started with.

The version set keeps weak references to every version it installed. A table may be deleted only when it's in neither the current version nor any version a weak reference can still reach.

On Unix, deleting a file a process still has open doesn't break that process's reads. But it does break a design that reopens files by name (a table cache), and it fails outright on Windows. LevelDB computes the live set the same way, as the union of all live versions' files.

---

### 5. Why write a new manifest at every open instead of appending to the old one?

After a crash the old manifest's tail may be torn. Appending after a torn record would make the new records unreachable: a reader stops at the damage. That's the same rule as for the write-ahead log.

Starting fresh, with a snapshot of the whole state as its first edit, also bounds the manifest's size: it only grows by the edits since the last open. RocksDB additionally rotates when the manifest passes a size limit, which matters once compaction writes many edits.

---

### 6. The manifest and the directory disagree. What do you do?

It depends on which way they disagree:

- **A file on disk that the manifest doesn't list** is an orphan from an interrupted operation. Delete it.
- **A file the manifest lists that's missing**, or the wrong size, or holding data newer than the manifest says, is corruption. Refuse to open, because guessing could lose or resurrect data.
- **A log numbered below `log_number`** is a leftover. Delete it unread.
- **No `CURRENT`, but logs or tables present** means `CURRENT` was lost. Refuse, rather than start an empty database over the data. This only works because the very first open writes `CURRENT` before any log exists, so "new" and "lost" can be told apart.

---

### 7. LevelDB's manifest, RocksDB's, and keeping metadata in a database: what's the trade?

- **LevelDB:** a log of tagged `VersionEdit`s, `CURRENT` replaced by rename, a new manifest per open. Simple and well understood.
- **RocksDB:** the same core, plus size-based rotation, column families, atomic flush across column families, and per-file checksums in the manifest that open can verify.
- **A metadata table inside a B-tree or a separate store** (WiredTiger's metadata table, or systems that keep catalogs in another database) gives you queries and transactions over metadata. The price is that the metadata store itself needs crash recovery, so it's more machinery to get the same atomic switch.

In every design, one atomic write switches from the old file set to the new one.

---

### 8. How do you test that metadata changes are crash-safe?

Run every change on a simulated filesystem that tracks what's durable.
- Kill the process after every possible number of filesystem calls.
- Crash, both by dropping everything unsynced and by keeping an arbitrary subset of unsynced directory changes.
- Reopen, and check the data and that the directory is clean.

Then **break the code on purpose** and require a named test to fail.

Two traps showed up in strata:
- **A crash model too kind to catch the bug.** The simulator kept unsynced renames over existing files, so it had to be made stricter first.
- **Tests that pass for the wrong reason.** One mutation was caught by the test's setup, not by the scenario it was for. A file-reuse test skipped exactly the names a reuse would produce.

So always check *which* assertion fails, not just that one does.
