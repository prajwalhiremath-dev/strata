//! Running a compaction's merge: which entries survive, and writing them
//! out as new tables.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::Compaction;
use crate::Result;
use crate::db::files::table_name;
use crate::fs::FileSystem;
use crate::iter::{InternalIterator, LevelIter, MergingIter};
use crate::key::{SeqNo, ValueKind, parse_encoded, user_key};
use crate::options::Options;
use crate::sstable::{Table, TableBuilder};
use crate::version::FileMeta;
use crate::version::set::{TableFile, Version};

/// Decides, entry by entry, what a compaction keeps. Entries must arrive
/// in internal-key order, so a user key's versions come newest first.
///
/// - **Shadowed:** an entry is dropped when an earlier (newer) entry for
///   the same user key has `seqno <= smallest_snapshot`. Every reader's
///   snapshot is at least `smallest_snapshot`, so every reader stops at
///   that newer entry.
/// - **Tombstone:** a `Delete` with `seqno <= smallest_snapshot` is dropped
///   too when no deeper level can hold the key: there is nothing left for
///   it to hide.
///
/// A dropped tombstone still counts as the newer entry. Forgetting it would
/// let the older `Put` behind it through, bringing a deleted key back.
pub(crate) struct DropRule {
    smallest_snapshot: SeqNo,
    current: Option<Vec<u8>>,
    /// Seqno of the previous entry for `current` (kept or dropped);
    /// `u64::MAX` before the first.
    last_seqno: u64,
}

impl DropRule {
    pub(crate) fn new(smallest_snapshot: SeqNo) -> DropRule {
        DropRule {
            smallest_snapshot,
            current: None,
            last_seqno: u64::MAX,
        }
    }

    /// Whether to keep the entry with encoded internal key `key`.
    /// `is_base(user_key)` says no deeper level can hold the key. A key too
    /// short to parse is `Corruption`.
    pub(crate) fn keep(&mut self, key: &[u8], is_base: impl FnOnce(&[u8]) -> bool) -> Result<bool> {
        let (uk, seqno, kind) = parse_encoded(key)?;
        if self.current.as_deref() != Some(uk) {
            self.current = Some(uk.to_vec());
            self.last_seqno = u64::MAX;
        }
        let drop = self.last_seqno <= self.smallest_snapshot
            || (kind == ValueKind::Delete && seqno <= self.smallest_snapshot && is_base(uk));
        self.last_seqno = seqno;
        Ok(!drop)
    }
}

/// Merge `c`'s inputs, keep what [`DropRule`] keeps, and write the
/// survivors to new tables `{n}.sst` in `dir` (numbers from
/// `next_number`). An output is cut once it reaches about
/// `table_target_size`, but only between user keys, so a key's versions
/// never span two outputs. Each output is finished (synced), then the
/// directory is synced once.
///
/// Returns the opened outputs in key order: possibly none, if nothing
/// survives. On error, outputs already created are removed (best effort)
/// and nothing about the database has changed.
pub(crate) fn write_outputs(
    fs: &dyn FileSystem,
    dir: &Path,
    c: &Compaction,
    version: &Version,
    smallest_snapshot: SeqNo,
    opts: &Options,
    next_number: &mut dyn FnMut() -> u64,
) -> Result<Vec<Arc<TableFile>>> {
    let mut created = Vec::new();
    let result = write_all(
        fs,
        dir,
        c,
        version,
        smallest_snapshot,
        opts,
        next_number,
        &mut created,
    );
    if result.is_err() {
        for path in &created {
            let _ = fs.remove(path);
        }
    }
    result
}

/// An output being written.
struct Output {
    number: u64,
    path: PathBuf,
    builder: TableBuilder,
    last_key: Vec<u8>,
}

fn finish(out: Output) -> Result<(u64, PathBuf, crate::sstable::TableMeta)> {
    Ok((out.number, out.path, out.builder.finish()?))
}

#[allow(clippy::too_many_arguments)]
fn write_all(
    fs: &dyn FileSystem,
    dir: &Path,
    c: &Compaction,
    version: &Version,
    smallest_snapshot: SeqNo,
    opts: &Options,
    next_number: &mut dyn FnMut() -> u64,
    created: &mut Vec<PathBuf>,
) -> Result<Vec<Arc<TableFile>>> {
    let mut children: Vec<Box<dyn InternalIterator>> = c.inputs[0]
        .iter()
        .map(|t| Box::new(t.table.iter_arc()) as Box<dyn InternalIterator>)
        .collect();
    if !c.inputs[1].is_empty() {
        children.push(Box::new(LevelIter::new(c.inputs[1].clone())));
    }
    let mut merged = MergingIter::new(children);
    merged.seek_to_first()?;

    let output_level = c.level + 1;
    let target = opts.compaction.table_target_size;
    let mut rule = DropRule::new(smallest_snapshot);
    let mut current: Option<Output> = None;
    let mut outputs = Vec::new();
    while merged.valid() {
        let key = merged.key();
        if rule.keep(key, |uk| version.is_base_level_for(uk, output_level))? {
            if let Some(out) = &current
                && out.builder.estimated_size() >= target
                && user_key(&out.last_key) != user_key(key)
            {
                outputs.push(finish(current.take().expect("checked"))?);
            }
            if current.is_none() {
                let number = next_number();
                let path = dir.join(table_name(number));
                created.push(path.clone());
                current = Some(Output {
                    number,
                    builder: TableBuilder::new(fs.create(&path)?, opts.table.clone())?,
                    path,
                    last_key: Vec::new(),
                });
            }
            let out = current.as_mut().expect("just set");
            out.builder.add(key, merged.value())?;
            out.last_key.clear();
            out.last_key.extend_from_slice(key);
        }
        merged.next()?;
    }
    if let Some(out) = current {
        outputs.push(finish(out)?);
    }
    if outputs.is_empty() {
        return Ok(Vec::new());
    }
    fs.sync_dir(dir)?;
    outputs
        .into_iter()
        .map(|(number, path, meta)| {
            Ok(Arc::new(TableFile {
                table: Arc::new(Table::open(fs.open_random(&path)?)?),
                meta: FileMeta {
                    number,
                    file_size: meta.file_size,
                    smallest: meta.smallest,
                    largest: meta.largest,
                },
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{FileSystem, SimFs};
    use crate::key::{InternalKey, ValueKind, compare_encoded, parse_encoded};
    use crate::options::{CompactionOptions, Options};
    use crate::sstable::TableOptions;
    use crate::version::NUM_LEVELS;
    use crate::version::set::testutil::{build_table, version_of};
    use proptest::prelude::*;
    use std::collections::BTreeSet;
    use std::path::Path;

    fn put(k: &str, s: u64) -> Vec<u8> {
        InternalKey::new(k.as_bytes(), s, ValueKind::Put).encode()
    }
    fn del(k: &str, s: u64) -> Vec<u8> {
        InternalKey::new(k.as_bytes(), s, ValueKind::Delete).encode()
    }

    fn survivors(keys: &[Vec<u8>], smallest: u64, base: bool) -> Vec<Vec<u8>> {
        let mut rule = DropRule::new(smallest);
        keys.iter()
            .filter(|k| rule.keep(k, |_| base).unwrap())
            .cloned()
            .collect()
    }

    #[test]
    fn dropped_tombstone_hides_older_versions() {
        let input = [del("k", 9), put("k", 5), put("k", 2)];
        assert!(survivors(&input, 10, true).is_empty());
    }

    #[test]
    fn tombstone_kept_above_deeper_data() {
        let input = [del("k", 9), put("k", 5), put("k", 2)];
        assert_eq!(survivors(&input, 10, false), vec![del("k", 9)]);
    }

    #[test]
    fn versions_newer_than_smallest_snapshot_kept() {
        let input = [put("k", 9), put("k", 7), put("k", 3)];
        assert_eq!(survivors(&input, 8, true), vec![put("k", 9), put("k", 7)]);
    }

    #[test]
    fn bad_key_is_corruption() {
        let mut rule = DropRule::new(5);
        assert!(matches!(
            rule.keep(b"short", |_| true),
            Err(crate::Error::Corruption(_))
        ));
    }

    /// Each user key's versions, newest first: (seqno, `Some(value)` for a
    /// put, `None` for a tombstone).
    type Versions = std::collections::BTreeMap<Vec<u8>, Vec<(u64, Option<Vec<u8>>)>>;

    fn by_key(entries: &[(Vec<u8>, Vec<u8>)]) -> Versions {
        let mut out = Versions::new();
        for (k, v) in entries {
            let (uk, seq, kind) = parse_encoded(k).unwrap();
            let value = (kind == ValueKind::Put).then(|| v.clone());
            out.entry(uk.to_vec()).or_default().push((seq, value));
        }
        out
    }

    /// What a reader at snapshot `s` gets for `key`; a key with no visible
    /// entry falls through to `deeper` (data in a deeper level).
    fn resolve(versions: &Versions, key: &[u8], s: u64, deeper: bool) -> Option<Vec<u8>> {
        match versions
            .get(key)
            .and_then(|vs| vs.iter().find(|(seq, _)| *seq <= s))
        {
            Some((_, value)) => value.clone(),
            None => deeper.then(|| b"deep".to_vec()),
        }
    }

    fn key() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(b'a'..=b'e', 1..=3)
    }

    proptest! {
        #[test]
        fn drop_rule_matches_model(
            history in proptest::collection::vec((key(), proptest::option::of(any::<u8>())), 0..200),
            deeper in proptest::collection::btree_set(key(), 0..10),
            pick in any::<u64>(),
        ) {
            let n = history.len() as u64;
            let smallest = if n == 0 { 0 } else { pick % (n + 1) };
            let mut entries: Vec<(Vec<u8>, Vec<u8>)> = history
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    let seq = i as u64 + 1;
                    match v {
                        Some(v) => (InternalKey::new(k, seq, ValueKind::Put).encode(), vec![*v]),
                        None => (InternalKey::new(k, seq, ValueKind::Delete).encode(), vec![]),
                    }
                })
                .collect();
            entries.sort_by(|a, b| compare_encoded(&a.0, &b.0));
            let mut rule = DropRule::new(smallest);
            let kept: Vec<_> = entries
                .iter()
                .filter(|(k, _)| rule.keep(k, |uk| !deeper.contains(uk)).unwrap())
                .cloned()
                .collect();
            let (kept, entries) = (by_key(&kept), by_key(&entries));
            let keys: BTreeSet<Vec<u8>> =
                history.iter().map(|(k, _)| k.clone()).chain(deeper.iter().cloned()).collect();
            // A spread of snapshots from `smallest` to the top, both ends included.
            let step = ((n - smallest) / 8).max(1);
            let snapshots: BTreeSet<u64> = (smallest..=n).step_by(step as usize).chain([n]).collect();
            for &s in &snapshots {
                for k in &keys {
                    let d = deeper.contains(k);
                    prop_assert_eq!(
                        resolve(&kept, k, s, d),
                        resolve(&entries, k, s, d),
                        "key {:?} at snapshot {} (smallest {})", k, s, smallest
                    );
                }
            }
        }
    }

    fn out_dir(fs: &SimFs) -> &'static Path {
        let d = Path::new("/out");
        fs.create_dir_all(d).unwrap();
        d
    }

    fn options(target: u64) -> Options {
        Options {
            compaction: CompactionOptions {
                table_target_size: target,
                ..Default::default()
            },
            table: TableOptions::default(),
            ..Default::default()
        }
    }

    fn levels(l: Vec<Vec<Arc<TableFile>>>) -> Version {
        let mut l = l;
        l.resize(NUM_LEVELS, Vec::new());
        version_of(l)
    }

    fn l0_compaction(v: &Version) -> Compaction {
        Compaction {
            level: 0,
            inputs: [v.files(0).to_vec(), Vec::new()],
            trivial_move: false,
        }
    }

    fn run(fs: &SimFs, v: &Version, smallest: u64, target: u64) -> Vec<Arc<TableFile>> {
        let mut n = 100;
        write_outputs(
            fs,
            out_dir(fs),
            &l0_compaction(v),
            v,
            smallest,
            &options(target),
            &mut || {
                n += 1;
                n
            },
        )
        .unwrap()
    }

    fn contents(t: &TableFile) -> Vec<Vec<u8>> {
        let mut it = t.table.iter();
        it.seek_to_first().unwrap();
        let mut out = Vec::new();
        while it.valid() {
            out.push(it.key().to_vec());
            it.next().unwrap();
        }
        out
    }

    #[test]
    fn outputs_split_only_between_user_keys() {
        let fs = SimFs::new();
        let input: Vec<_> = [put("a", 3), put("a", 2), put("a", 1), put("b", 1)]
            .into_iter()
            .map(|k| (k, b"v".to_vec()))
            .collect();
        let v = levels(vec![vec![build_table(&fs, 1, &input)]]);
        let out = run(&fs, &v, 0, 1);
        let got: Vec<_> = out.iter().map(|t| contents(t)).collect();
        assert_eq!(
            got,
            vec![
                vec![put("a", 3), put("a", 2), put("a", 1)],
                vec![put("b", 1)]
            ]
        );
        assert_eq!(out[0].meta.number, 101);
        assert_eq!(out[1].meta.number, 102);
    }

    #[test]
    fn outputs_cut_near_target() {
        let fs = SimFs::new();
        let input: Vec<_> = (0..2000)
            .map(|i| (put(&format!("key{i:06}"), 1), vec![7u8; 40]))
            .collect();
        let v = levels(vec![vec![build_table(&fs, 1, &input)]]);
        let target = 4096;
        let out = run(&fs, &v, 0, target);
        assert!(out.len() > 5, "{} outputs", out.len());
        for t in &out {
            assert!(t.meta.file_size <= target + 1024, "{}", t.meta.file_size);
        }
        for pair in out.windows(2) {
            assert!(compare_encoded(&pair[0].meta.largest, &pair[1].meta.smallest).is_lt());
        }
        let all: Vec<_> = out.iter().flat_map(|t| contents(t)).collect();
        let want: Vec<_> = input.iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(all, want);
    }

    #[test]
    fn nothing_survives_writes_nothing() {
        let fs = SimFs::new();
        let input: Vec<_> = [del("a", 3), del("b", 2), del("c", 1)]
            .into_iter()
            .map(|k| (k, Vec::new()))
            .collect();
        let v = levels(vec![vec![build_table(&fs, 1, &input)]]);
        assert!(run(&fs, &v, 10, 1).is_empty());
        assert!(fs.list(Path::new("/out")).unwrap().is_empty());
    }

    #[test]
    fn is_base_level_for() {
        let fs = SimFs::new();
        let l3 = vec![build_table(
            &fs,
            1,
            &[(put("m", 1), vec![]), (put("p", 1), vec![])],
        )];
        let v = levels(vec![vec![], vec![], vec![], l3]);
        assert!(!v.is_base_level_for(b"n", 1), "an L3 table holds n's range");
        assert!(v.is_base_level_for(b"a", 1), "a falls in no deeper table");
        assert!(v.is_base_level_for(b"n", 3), "nothing deeper than L3");
        assert!(levels(vec![]).is_base_level_for(b"n", 1));
    }
}
