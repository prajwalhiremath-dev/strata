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

use super::state::ManifestState;
use super::{FileMeta, NUM_LEVELS, VersionEdit};
use crate::Result;
use crate::key::{SeqNo, compare_encoded};
use crate::sstable::Table;
use crate::wal::WalWriter;

/// An open table and what the manifest records about it.
pub(crate) struct TableFile {
    pub(crate) meta: FileMeta,
    pub(crate) table: Table,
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

    pub(crate) fn table_numbers(&self) -> impl Iterator<Item = u64> + '_ {
        self.levels.iter().flatten().map(|t| t.meta.number)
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

    pub(crate) fn last_sequence(&self) -> SeqNo {
        self.state.last_sequence.unwrap_or(0)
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

#[cfg(test)]
mod tests {
    use super::super::manifest::{create_manifest, delete_obsolete_files, read_manifest};
    use super::*;
    use crate::db::files::{manifest_name, table_name};
    use crate::fs::{FileSystem, SimFs};
    use crate::key::{InternalKey, MAX_SEQNO, ValueKind};
    use crate::memtable::Lookup;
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
            table: Table::open(fs.open_random(&path).unwrap()).unwrap(),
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

    #[test]
    fn new_file_numbers_are_unique() {
        let fs = SimFs::new();
        let mut vs = new_set(&fs);
        assert_eq!((vs.new_file_number(), vs.new_file_number()), (100, 101));
        assert_eq!(vs.state().next_file_number, Some(102));
    }
}
