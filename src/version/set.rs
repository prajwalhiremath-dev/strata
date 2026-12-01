//! [`Version`]: an immutable set of open tables per level, and
//! [`VersionSet`]: the current version plus every older one a reader may
//! still hold.
//!
//! A version never changes. A flush (and from M7, a compaction) builds a
//! new one and installs it. Readers hold an `Arc<Version>` for as long as
//! they read, so the tables it names stay usable for them even after a
//! newer version dropped those tables. The version set keeps a `Weak` to
//! each version it installed: a table may be deleted only once no
//! upgradable `Weak` names it.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use std::path::Path;

use super::manifest::{create_manifest, write_current};
use super::state::ManifestState;
use super::{FileMeta, NUM_LEVELS, VersionEdit};
use crate::Result;
use crate::fs::FileSystem;
use crate::iter::{InternalIterator, LevelIter};
use crate::key::{InternalKey, MAX_SEQNO, SeqNo, ValueKind, compare_encoded, user_key};
use crate::memtable::Lookup;
use crate::sstable::Table;
use crate::wal::WalWriter;

/// An open table and what the manifest records about it.
pub(crate) struct TableFile {
    pub(crate) meta: FileMeta,
    pub(crate) table: Arc<Table>,
}

#[derive(Default)]
pub(crate) struct Version {
    /// L0 newest first (highest number first); deeper levels by smallest key.
    levels: [Vec<Arc<TableFile>>; NUM_LEVELS],
}

impl Version {
    pub(crate) fn files(&self, level: usize) -> &[Arc<TableFile>] {
        &self.levels[level]
    }

    /// Total file size of `level`'s tables.
    pub(crate) fn level_bytes(&self, level: usize) -> u64 {
        self.levels[level].iter().map(|t| t.meta.file_size).sum()
    }

    pub(crate) fn table_numbers(&self) -> impl Iterator<Item = u64> + '_ {
        self.levels.iter().flatten().map(|t| t.meta.number)
    }

    /// The newest version of `user_key` visible at `snapshot` in this
    /// version's tables. First `Found` or `Deleted` wins.
    ///
    /// - **L0**, newest first. Tables may overlap, so each is a candidate,
    ///   but one whose user-key range can't hold the key is skipped
    ///   without a read.
    /// - **Each deeper level** holds disjoint tables sorted by key, so one
    ///   binary search finds the only candidate: the first table whose
    ///   `largest` is `>=` the lookup key `(user_key, snapshot, Put)` **in
    ///   internal-key order**. Searching by user key alone would be wrong
    ///   when a key's versions span two tables: it would pick the earlier
    ///   table even when the visible version is in the later one.
    pub(crate) fn get(&self, key: &[u8], snapshot: SeqNo) -> Result<Lookup> {
        for t in &self.levels[0] {
            if key < user_key(&t.meta.smallest) || key > user_key(&t.meta.largest) {
                continue;
            }
            match t.table.get(key, snapshot)? {
                Lookup::NotFound => {}
                decided => return Ok(decided),
            }
        }
        let lookup = InternalKey::new(key, snapshot.min(MAX_SEQNO), ValueKind::Put).encode();
        for files in &self.levels[1..] {
            let i = files.partition_point(|t| compare_encoded(&t.meta.largest, &lookup).is_lt());
            let Some(t) = files.get(i) else { continue };
            if key < user_key(&t.meta.smallest) {
                continue; // the key falls in the gap before this table
            }
            match t.table.get(key, snapshot)? {
                Lookup::NotFound => {}
                decided => return Ok(decided),
            }
        }
        Ok(Lookup::NotFound)
    }

    /// True when no level deeper than `output_level` has a table whose
    /// user-key range holds `user_key`: a tombstone written to
    /// `output_level` would have nothing left to hide.
    pub(crate) fn is_base_level_for(&self, user_key: &[u8], output_level: usize) -> bool {
        self.levels
            .iter()
            .skip(output_level + 1)
            .flatten()
            .all(|t| {
                user_key < crate::key::user_key(&t.meta.smallest)
                    || user_key > crate::key::user_key(&t.meta.largest)
            })
    }

    /// Cursors over every table: one per L0 table (newest first), then one
    /// [`LevelIter`] per non-empty deeper level.
    pub(crate) fn iterators(&self) -> Vec<Box<dyn InternalIterator>> {
        let mut out: Vec<Box<dyn InternalIterator>> = self.levels[0]
            .iter()
            .map(|t| Box::new(t.table.iter_arc()) as Box<dyn InternalIterator>)
            .collect();
        for files in self.levels[1..].iter().filter(|f| !f.is_empty()) {
            out.push(Box::new(LevelIter::new(files.clone())));
        }
        out
    }

    /// A new version: this one, minus `edit`'s deletions, plus its additions.
    /// `added` holds the opened table for every file `edit` adds.
    pub(crate) fn apply(&self, edit: &VersionEdit, added: &[Arc<TableFile>]) -> Version {
        let mut levels = self.levels.clone();
        for (level, files) in levels.iter_mut().enumerate() {
            files.retain(|t| !edit.deleted_files.contains(&(level, t.meta.number)));
        }
        for (level, meta) in &edit.new_files {
            let table = added
                .iter()
                .find(|t| t.meta.number == meta.number)
                .expect("every added file comes with its opened table");
            levels[*level].push(table.clone());
        }
        for (level, files) in levels.iter_mut().enumerate() {
            if level == 0 {
                files.sort_by_key(|t| std::cmp::Reverse(t.meta.number));
            } else {
                files.sort_by(|a, b| compare_encoded(&a.meta.smallest, &b.meta.smallest));
            }
        }
        Version { levels }
    }
}

/// The current version, the manifest it is recorded in, and weak handles to
/// every version installed since open. Owned by the writer (under its lock).
pub(crate) struct VersionSet {
    state: ManifestState,
    current: Arc<Version>,
    held: Vec<Weak<Version>>,
    manifest: WalWriter,
    manifest_number: u64,
}

impl VersionSet {
    /// `state` must be complete and `version` must hold exactly its tables;
    /// `manifest` is the open manifest that recorded `state`.
    pub(crate) fn new(
        state: ManifestState,
        version: Version,
        manifest: WalWriter,
        manifest_number: u64,
    ) -> VersionSet {
        let current = Arc::new(version);
        VersionSet {
            state,
            held: vec![Arc::downgrade(&current)],
            current,
            manifest,
            manifest_number,
        }
    }

    pub(crate) fn current(&self) -> Arc<Version> {
        self.current.clone()
    }

    pub(crate) fn state(&self) -> &ManifestState {
        &self.state
    }

    pub(crate) fn manifest_number(&self) -> u64 {
        self.manifest_number
    }

    /// Allocate a file number (logs, tables and manifests share them).
    pub(crate) fn new_file_number(&mut self) -> u64 {
        let next = self.state.next_file_number.get_or_insert(1);
        let n = *next;
        *next += 1;
        n
    }

    pub(crate) fn log_number(&self) -> u64 {
        self.state.log_number.unwrap_or(0)
    }

    /// Record `edit` in the manifest and install the version it describes:
    ///
    /// 1. check it against the current state (nothing changes if it fails);
    /// 2. append it to the manifest and sync. **This is the commit point.**
    ///    A failure here leaves the manifest possibly ending in a partial
    ///    record, so the caller must poison;
    /// 3. adopt the new state, build the new version and install it.
    pub(crate) fn log_and_apply(
        &mut self,
        edit: VersionEdit,
        added: Vec<Arc<TableFile>>,
    ) -> Result<Arc<Version>> {
        let mut next = self.state.clone();
        next.apply(&edit)?;
        self.manifest.add_record(&edit.encode())?;
        self.manifest.sync()?;
        self.state = next;
        let version = Arc::new(self.current.apply(&edit, &added));
        self.held.push(Arc::downgrade(&version));
        self.current = version.clone();
        Ok(version)
    }

    /// Once the manifest has reached `max_size` bytes, start a new one:
    ///
    /// 1. allocate its number;
    /// 2. write `MANIFEST-{n}` holding one edit, a snapshot of the whole
    ///    state, and sync it;
    /// 3. point `CURRENT` at it ([`write_current`]: its directory sync
    ///    makes the new manifest's name durable before the rename);
    /// 4. append later edits to it.
    ///
    /// The old manifest is obsolete from step 3 and the next
    /// `delete_obsolete_files` removes it. A crash before step 3 leaves the
    /// old manifest current, complete, and the new one an orphan. A failure
    /// must poison: `CURRENT` may already name the new manifest.
    pub(crate) fn rotate_if_needed(
        &mut self,
        fs: &dyn FileSystem,
        dir: &Path,
        max_size: u64,
    ) -> Result<()> {
        if self.manifest.len() < max_size {
            return Ok(());
        }
        let number = self.new_file_number();
        let manifest = create_manifest(fs, dir, number, &self.state.snapshot())?;
        write_current(fs, dir, number)?;
        self.manifest = manifest;
        self.manifest_number = number;
        Ok(())
    }

    /// Numbers of every table in the current version or in any older
    /// version some reader still holds. Forgets versions nobody holds.
    pub(crate) fn live_tables(&mut self) -> BTreeSet<u64> {
        let mut live: BTreeSet<u64> = self.current.table_numbers().collect();
        self.held.retain(|weak| match weak.upgrade() {
            Some(v) => {
                live.extend(v.table_numbers());
                true
            }
            None => false,
        });
        live
    }
}

/// Builds versions by hand on a `SimFs`, for tests of the read paths
/// before compaction can create deeper levels.
#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use crate::fs::{FileSystem, SimFs};
    use crate::sstable::{TableBuilder, TableOptions};
    use std::path::Path;

    /// Write table `#number` from `entries` (sorted encoded internal keys)
    /// and open it. No bloom filter, so tests can count block reads that a
    /// filter would otherwise hide.
    pub(crate) fn build_table(
        fs: &SimFs,
        number: u64,
        entries: &[(Vec<u8>, Vec<u8>)],
    ) -> Arc<TableFile> {
        let dir = Path::new("/levels");
        fs.create_dir_all(dir).unwrap();
        let path = dir.join(format!("{number:06}.sst"));
        let opts = TableOptions {
            bloom_bits_per_key: 0,
            ..Default::default()
        };
        let mut b = TableBuilder::new(fs.create(&path).unwrap(), opts).unwrap();
        for (k, v) in entries {
            b.add(k, v).unwrap();
        }
        let meta = b.finish().unwrap();
        Arc::new(TableFile {
            meta: FileMeta {
                number,
                file_size: meta.file_size,
                smallest: meta.smallest,
                largest: meta.largest,
            },
            table: Arc::new(Table::open(fs.open_random(&path).unwrap()).unwrap()),
        })
    }

    /// A version holding `levels[l]` at level `l`, checked against the
    /// manifest's rules (so an overlapping L1+ in a test is a test bug).
    pub(crate) fn version_of(levels: Vec<Vec<Arc<TableFile>>>) -> Version {
        let edit = VersionEdit {
            new_files: levels
                .iter()
                .enumerate()
                .flat_map(|(l, files)| files.iter().map(move |t| (l, t.meta.clone())))
                .collect(),
            ..Default::default()
        };
        ManifestState::default()
            .apply(&edit)
            .expect("the levels obey the manifest's rules");
        let added: Vec<_> = levels.into_iter().flatten().collect();
        Version::default().apply(&edit, &added)
    }
}

#[cfg(test)]
mod tests {
    use super::super::manifest::{create_manifest, delete_obsolete_files, read_manifest};
    use super::*;
    use crate::db::files::{manifest_name, table_name};
    use crate::fs::{FileSystem, SimFs};
    use crate::sstable::{TableBuilder, TableOptions};
    use std::path::Path;

    fn dir() -> &'static Path {
        Path::new("/db")
    }

    /// Write table `#n` holding one key, `k{n}` = `v{n}`, and open it.
    fn table(fs: &SimFs, n: u64) -> Arc<TableFile> {
        let path = dir().join(table_name(n));
        let key = InternalKey::new(format!("k{n}").as_bytes(), n, ValueKind::Put).encode();
        let mut b = TableBuilder::new(fs.create(&path).unwrap(), TableOptions::default()).unwrap();
        b.add(&key, format!("v{n}").as_bytes()).unwrap();
        let meta = b.finish().unwrap();
        fs.sync_dir(dir()).unwrap();
        Arc::new(TableFile {
            meta: FileMeta {
                number: n,
                file_size: meta.file_size,
                smallest: meta.smallest,
                largest: meta.largest,
            },
            table: Arc::new(Table::open(fs.open_random(&path).unwrap()).unwrap()),
        })
    }

    fn add_edit(tables: &[Arc<TableFile>]) -> VersionEdit {
        VersionEdit {
            new_files: tables.iter().map(|t| (0, t.meta.clone())).collect(),
            ..Default::default()
        }
    }

    fn new_set(fs: &SimFs) -> VersionSet {
        fs.create_dir_all(dir()).unwrap();
        let mut state = ManifestState::default();
        let first = VersionEdit {
            log_number: Some(0),
            next_file_number: Some(100),
            last_sequence: Some(0),
            ..Default::default()
        };
        state.apply(&first).unwrap();
        let manifest = create_manifest(fs, dir(), 1, &first).unwrap();
        VersionSet::new(state, Version::default(), manifest, 1)
    }

    fn numbers(v: &Version, level: usize) -> Vec<u64> {
        v.files(level).iter().map(|t| t.meta.number).collect()
    }

    #[test]
    fn l0_newest_first() {
        let fs = SimFs::new();
        let mut vs = new_set(&fs);
        let t: Vec<_> = [3, 9, 5].into_iter().map(|n| table(&fs, n)).collect();
        vs.log_and_apply(add_edit(&t), t.clone()).unwrap();
        assert_eq!(numbers(&vs.current(), 0), vec![9, 5, 3]);
    }

    #[test]
    fn log_and_apply_appends_and_installs() {
        let fs = SimFs::new();
        let mut vs = new_set(&fs);
        let t = vec![table(&fs, 4)];
        let edit = add_edit(&t);
        vs.log_and_apply(edit.clone(), t).unwrap();
        let path = dir().join(manifest_name(1));
        let edits = read_manifest(&fs, &path).unwrap();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[1], edit);
        assert_eq!(numbers(&vs.current(), 0), vec![4]);
        assert_eq!(vs.state().levels[0].len(), 1);
    }

    #[test]
    fn rejected_edit_changes_nothing() {
        let fs = SimFs::new();
        let mut vs = new_set(&fs);
        let t = vec![table(&fs, 4)];
        vs.log_and_apply(add_edit(&t), t.clone()).unwrap();
        let path = dir().join(manifest_name(1));
        let size = fs.file_len(&path);
        let state = vs.state().clone();
        assert!(vs.log_and_apply(add_edit(&t), t).is_err(), "added twice");
        assert_eq!(fs.file_len(&path), size, "nothing appended");
        assert_eq!(vs.state(), &state);
        assert_eq!(numbers(&vs.current(), 0), vec![4]);
    }

    #[test]
    fn failed_append_changes_nothing() {
        let fs = SimFs::new();
        let mut vs = new_set(&fs);
        let t = vec![table(&fs, 4)];
        fs.fail_next_sync();
        assert!(vs.log_and_apply(add_edit(&t), t).is_err());
        assert!(vs.state().levels[0].is_empty());
        assert!(vs.current().files(0).is_empty());
    }

    #[test]
    fn held_version_keeps_tables_live() {
        let fs = SimFs::new();
        let mut vs = new_set(&fs);
        let t = vec![table(&fs, 2), table(&fs, 3)];
        vs.log_and_apply(add_edit(&t), t).unwrap();

        let reader = vs.current(); // a reader starts with #2 and #3
        let drop_2 = VersionEdit {
            deleted_files: [(0, 2)].into(),
            ..Default::default()
        };
        vs.log_and_apply(drop_2, vec![]).unwrap();
        assert_eq!(numbers(&vs.current(), 0), vec![3]);

        let live = vs.live_tables();
        assert!(live.contains(&2), "the reader still uses #2");
        delete_obsolete_files(&fs, dir(), 0, 1, &live).unwrap();
        fs.sync_dir(dir()).unwrap(); // SimFs drops removed files' bytes here
        let t2 = reader.files(0).iter().find(|t| t.meta.number == 2).unwrap();
        assert_eq!(
            t2.table.get(b"k2", MAX_SEQNO).unwrap(),
            Lookup::Found(b"v2".to_vec()),
            "the reader can still read #2"
        );

        drop(reader);
        let live = vs.live_tables();
        assert!(!live.contains(&2));
        delete_obsolete_files(&fs, dir(), 0, 1, &live).unwrap();
        assert!(
            fs.file_len(&dir().join(table_name(2))).is_none(),
            "now it goes"
        );
        assert!(fs.file_len(&dir().join(table_name(3))).is_some());
    }

    use super::testutil::{build_table, version_of};
    use crate::key::ValueKind::{Delete, Put};

    fn e(user: &[u8], seq: u64, kind: ValueKind) -> (Vec<u8>, Vec<u8>) {
        let value = match kind {
            Put => format!("{}@{seq}", String::from_utf8_lossy(user)).into_bytes(),
            Delete => vec![],
        };
        (InternalKey::new(user, seq, kind).encode(), value)
    }

    fn found(user: &str, seq: u64) -> Lookup {
        Lookup::Found(format!("{user}@{seq}").into_bytes())
    }

    fn reads(t: &TableFile) -> u64 {
        t.table.data_block_reads()
    }

    #[test]
    fn get_l0_range_skip() {
        let fs = SimFs::new();
        let t = build_table(&fs, 1, &[e(b"m", 1, Put), e(b"p", 2, Put)]);
        let v = version_of(vec![vec![t.clone()]]);
        assert_eq!(v.get(b"a", MAX_SEQNO).unwrap(), Lookup::NotFound);
        assert_eq!(v.get(b"z", MAX_SEQNO).unwrap(), Lookup::NotFound);
        assert_eq!(reads(&t), 0, "keys outside the range read nothing");
        assert_eq!(v.get(b"m", MAX_SEQNO).unwrap(), found("m", 1));
        assert_eq!(reads(&t), 1);
    }

    #[test]
    fn get_l1_binary_search() {
        let fs = SimFs::new();
        // Table i holds "k{i}0" and "k{i}5".
        let tables: Vec<_> = (0..10u64)
            .map(|i| {
                let a = format!("k{i}0");
                let b = format!("k{i}5");
                build_table(
                    &fs,
                    i + 1,
                    &[e(a.as_bytes(), 1, Put), e(b.as_bytes(), 1, Put)],
                )
            })
            .collect();
        let v = version_of(vec![vec![], tables.clone()]);
        assert_eq!(v.get(b"k65", MAX_SEQNO).unwrap(), found("k65", 1));
        for (i, t) in tables.iter().enumerate() {
            assert_eq!(reads(t), u64::from(i == 6), "table {i}");
        }
        // Between tables 3 and 4: the search picks table 4, whose range
        // starts later, so nothing is read.
        assert_eq!(v.get(b"k37", MAX_SEQNO).unwrap(), Lookup::NotFound);
        assert_eq!(v.get(b"a", MAX_SEQNO).unwrap(), Lookup::NotFound);
        assert_eq!(v.get(b"z", MAX_SEQNO).unwrap(), Lookup::NotFound);
        let total: u64 = tables.iter().map(|t| reads(t)).sum();
        assert_eq!(total, 1, "only the first lookup read a block");
    }

    #[test]
    fn get_straddling_key() {
        for k5 in [Put, Delete] {
            let fs = SimFs::new();
            let a = build_table(&fs, 1, &[e(b"a", 3, Put), e(b"k", 9, Put), e(b"k", 7, Put)]);
            let b = build_table(&fs, 2, &[e(b"k", 5, k5), e(b"k", 2, Put), e(b"z", 1, Put)]);
            let v = version_of(vec![vec![], vec![a, b]]);
            assert_eq!(v.get(b"k", 10).unwrap(), found("k", 9));
            assert_eq!(v.get(b"k", 8).unwrap(), found("k", 7));
            let at6 = match k5 {
                Put => found("k", 5),
                Delete => Lookup::Deleted,
            };
            assert_eq!(v.get(b"k", 6).unwrap(), at6, "k@5 lives in the later table");
            assert_eq!(v.get(b"k", 3).unwrap(), found("k", 2));
            assert_eq!(v.get(b"k", 1).unwrap(), Lookup::NotFound);
        }
    }

    #[test]
    fn get_level_order() {
        let fs = SimFs::new();
        let l0 = build_table(&fs, 3, &[e(b"k", 30, Put)]);
        let l1 = build_table(&fs, 2, &[e(b"k", 20, Put)]);
        let l2 = build_table(&fs, 1, &[e(b"k", 10, Put)]);
        let v = version_of(vec![vec![l0], vec![l1.clone()], vec![l2.clone()]]);
        assert_eq!(v.get(b"k", MAX_SEQNO).unwrap(), found("k", 30));
        assert_eq!(v.get(b"k", 25).unwrap(), found("k", 20));
        assert_eq!(v.get(b"k", 15).unwrap(), found("k", 10));

        let tomb = build_table(&fs, 4, &[e(b"k", 40, Delete)]);
        let v = version_of(vec![vec![tomb], vec![l1], vec![l2]]);
        assert_eq!(v.get(b"k", MAX_SEQNO).unwrap(), Lookup::Deleted);
        assert_eq!(v.get(b"k", 39).unwrap(), found("k", 20));
    }

    #[test]
    fn new_file_numbers_are_unique() {
        let fs = SimFs::new();
        let mut vs = new_set(&fs);
        assert_eq!((vs.new_file_number(), vs.new_file_number()), (100, 101));
        assert_eq!(vs.state().next_file_number, Some(102));
    }
}
