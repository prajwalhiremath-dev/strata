//! [`ManifestState`]: what the manifest says, before any file is opened.
//!
//! Replaying a manifest applies its edits in order to an empty state. Only
//! once the last edit is applied are the tables opened. A table added by
//! one edit and deleted by a later one is never opened at all, and may
//! already be gone from the directory.

use std::collections::BTreeMap;

use super::{FileMeta, NUM_LEVELS, VersionEdit};
use crate::db::files::MAX_FILE_NUMBER;
use crate::key::{MAX_SEQNO, SeqNo, compare_encoded};
use crate::{Error, Result};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ManifestState {
    /// Per level: file number -> what the manifest says about it.
    pub(crate) levels: [BTreeMap<u64, FileMeta>; NUM_LEVELS],
    pub(crate) log_number: Option<u64>,
    pub(crate) next_file_number: Option<u64>,
    pub(crate) last_sequence: Option<SeqNo>,
}

fn corrupt(msg: String) -> Error {
    Error::Corruption(format!("manifest: {msg}"))
}

impl ManifestState {
    /// Apply one edit: its deletions first, then its additions (so an edit
    /// may move a file between levels). On error the state is unchanged.
    pub(crate) fn apply(&mut self, edit: &VersionEdit) -> Result<()> {
        let mut next = self.clone();
        for &(level, number) in &edit.deleted_files {
            if next.levels[level].remove(&number).is_none() {
                return Err(corrupt(format!(
                    "edit deletes table #{number} from L{level}, which isn't there"
                )));
            }
        }
        for (level, meta) in &edit.new_files {
            if next.levels.iter().any(|l| l.contains_key(&meta.number)) {
                return Err(corrupt(format!("table #{} added twice", meta.number)));
            }
            next.levels[*level].insert(meta.number, meta.clone());
        }
        next.check_levels_disjoint()?;
        for (slot, value) in [
            (&mut next.log_number, edit.log_number),
            (&mut next.next_file_number, edit.next_file_number),
            (&mut next.last_sequence, edit.last_sequence),
        ] {
            if value.is_some() {
                *slot = value;
            }
        }
        *self = next;
        Ok(())
    }

    /// Levels 1 and deeper must not overlap in internal-key order: sorted by
    /// `smallest`, each table's `largest` sorts before the next `smallest`.
    /// One user key's versions may still span two adjacent tables. Reads
    /// binary-search these levels (chapter 06), which is only correct if
    /// this holds.
    fn check_levels_disjoint(&self) -> Result<()> {
        for (level, files) in self.levels.iter().enumerate().skip(1) {
            let mut sorted: Vec<&FileMeta> = files.values().collect();
            sorted.sort_by(|a, b| compare_encoded(&a.smallest, &b.smallest));
            for pair in sorted.windows(2) {
                if compare_encoded(&pair[0].largest, &pair[1].smallest).is_ge() {
                    return Err(corrupt(format!(
                        "L{level} tables #{} and #{} overlap",
                        pair[0].number, pair[1].number
                    )));
                }
            }
        }
        Ok(())
    }

    /// The checks that only make sense after the last edit.
    pub(crate) fn check_complete(&self) -> Result<()> {
        let (Some(log), Some(next), Some(last)) =
            (self.log_number, self.next_file_number, self.last_sequence)
        else {
            return Err(corrupt(
                "log_number, next_file_number or last_sequence never set".into(),
            ));
        };
        // A valid CRC only proves the bytes are what was written. These
        // bounds keep a hostile or buggy manifest from handing the engine a
        // snapshot no internal key can hold, or a counter that overflows.
        if last > MAX_SEQNO {
            return Err(corrupt(format!("last_sequence {last} exceeds 56 bits")));
        }
        if next > MAX_FILE_NUMBER {
            return Err(corrupt(format!("next_file_number {next} is too large")));
        }
        if log >= next {
            return Err(corrupt(format!(
                "log_number {log} >= next_file_number {next}"
            )));
        }
        if let Some(n) = self.table_numbers().find(|&n| n >= next) {
            return Err(corrupt(format!("table #{n} >= next_file_number {next}")));
        }
        Ok(())
    }

    /// Every live table's number, all levels.
    pub(crate) fn table_numbers(&self) -> impl Iterator<Item = u64> + '_ {
        self.levels.iter().flat_map(|l| l.keys().copied())
    }

    /// One edit that rebuilds this whole state when applied to an empty one:
    /// the first record of every new manifest.
    pub(crate) fn snapshot(&self) -> VersionEdit {
        VersionEdit {
            log_number: self.log_number,
            next_file_number: self.next_file_number,
            last_sequence: self.last_sequence,
            deleted_files: Default::default(),
            new_files: self
                .levels
                .iter()
                .enumerate()
                .flat_map(|(level, files)| files.values().map(move |m| (level, m.clone())))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::{InternalKey, ValueKind};

    fn meta(number: u64) -> FileMeta {
        FileMeta {
            number,
            file_size: 100,
            smallest: InternalKey::new(b"a", 1, ValueKind::Put).encode(),
            largest: InternalKey::new(b"z", 1, ValueKind::Put).encode(),
        }
    }

    fn add(level: usize, number: u64) -> VersionEdit {
        VersionEdit {
            new_files: vec![(level, meta(number))],
            ..Default::default()
        }
    }

    fn delete(level: usize, number: u64) -> VersionEdit {
        VersionEdit {
            deleted_files: [(level, number)].into(),
            ..Default::default()
        }
    }

    fn counters(log: u64, next: u64) -> VersionEdit {
        VersionEdit {
            log_number: Some(log),
            next_file_number: Some(next),
            last_sequence: Some(9),
            ..Default::default()
        }
    }

    fn is_corrupt(r: Result<()>) -> bool {
        matches!(r, Err(Error::Corruption(_)))
    }

    #[test]
    fn apply_add_delete() {
        let mut s = ManifestState::default();
        s.apply(&add(0, 3)).unwrap();
        s.apply(&add(0, 4)).unwrap();
        s.apply(&delete(0, 3)).unwrap();
        assert_eq!(s.table_numbers().collect::<Vec<_>>(), vec![4]);
        // Moving a file between levels in one edit is allowed.
        let mut mv = delete(0, 4);
        mv.new_files.push((1, meta(4)));
        s.apply(&mv).unwrap();
        assert!(s.levels[0].is_empty() && s.levels[1].contains_key(&4));
    }

    fn ranged(number: u64, lo: (&[u8], u64), hi: (&[u8], u64)) -> FileMeta {
        FileMeta {
            number,
            file_size: 100,
            smallest: InternalKey::new(lo.0, lo.1, ValueKind::Put).encode(),
            largest: InternalKey::new(hi.0, hi.1, ValueKind::Put).encode(),
        }
    }

    fn add_meta(level: usize, m: FileMeta) -> VersionEdit {
        VersionEdit {
            new_files: vec![(level, m)],
            ..Default::default()
        }
    }

    #[test]
    fn rejects_overlapping_l1() {
        let mut s = ManifestState::default();
        s.apply(&add_meta(1, ranged(1, (b"a", 5), (b"f", 5))))
            .unwrap();
        let before = s.clone();
        for (lo, hi) in [
            ((b"e" as &[u8], 5), (b"k" as &[u8], 5)), // starts inside
            ((b"0", 5), (b"b", 5)),                   // ends inside
            ((b"0", 5), (b"z", 5)),                   // covers it
            ((b"f", 5), (b"g", 5)),                   // shares its largest key
        ] {
            let err = s.apply(&add_meta(1, ranged(2, lo, hi)));
            assert!(is_corrupt(err), "{lo:?}..{hi:?}");
            assert_eq!(s, before, "state unchanged");
        }
        // Two overlapping tables added by one edit are caught too.
        let mut two = add_meta(2, ranged(3, (b"a", 5), (b"m", 5)));
        two.new_files.push((2, ranged(4, (b"c", 5), (b"d", 5))));
        assert!(is_corrupt(s.apply(&two)));
        assert_eq!(s, before);
    }

    #[test]
    fn allows_adjacent_l1_and_any_l0() {
        let mut s = ManifestState::default();
        s.apply(&add_meta(1, ranged(1, (b"a", 5), (b"f", 5))))
            .unwrap();
        s.apply(&add_meta(1, ranged(2, (b"g", 5), (b"k", 5))))
            .unwrap();
        s.apply(&add_meta(1, ranged(3, (b"0", 5), (b"1", 5))))
            .unwrap();
        s.apply(&add_meta(0, ranged(4, (b"a", 5), (b"z", 5))))
            .unwrap();
        s.apply(&add_meta(0, ranged(5, (b"a", 6), (b"z", 6))))
            .unwrap();
        assert_eq!(s.levels[1].len(), 3);
        assert_eq!(s.levels[0].len(), 2);
    }

    #[test]
    fn straddling_user_key_is_allowed() {
        // A ends at k@7 and B starts at k@5: k@7 sorts before k@5, so the
        // tables don't overlap in internal-key order.
        let mut s = ManifestState::default();
        s.apply(&add_meta(1, ranged(1, (b"a", 3), (b"k", 7))))
            .unwrap();
        s.apply(&add_meta(1, ranged(2, (b"k", 5), (b"z", 1))))
            .unwrap();
        assert_eq!(s.levels[1].len(), 2);
        // The other way round they would overlap.
        let mut t = ManifestState::default();
        t.apply(&add_meta(1, ranged(1, (b"a", 3), (b"k", 5))))
            .unwrap();
        assert!(is_corrupt(
            t.apply(&add_meta(1, ranged(2, (b"k", 7), (b"z", 1))))
        ));
    }

    #[test]
    fn counters_are_kept_until_set_again() {
        let mut s = ManifestState::default();
        s.apply(&counters(5, 10)).unwrap();
        s.apply(&add(0, 7)).unwrap();
        assert_eq!((s.log_number, s.next_file_number), (Some(5), Some(10)));
        s.apply(&VersionEdit {
            log_number: Some(8),
            ..Default::default()
        })
        .unwrap();
        assert_eq!((s.log_number, s.next_file_number), (Some(8), Some(10)));
    }

    #[test]
    fn rejects_duplicate_add_and_missing_delete() {
        let mut s = ManifestState::default();
        s.apply(&add(0, 3)).unwrap();
        let before = s.clone();
        assert!(is_corrupt(s.apply(&add(0, 3))), "same level");
        assert!(is_corrupt(s.apply(&add(2, 3))), "another level");
        assert!(is_corrupt(s.apply(&delete(0, 9))), "absent");
        assert!(is_corrupt(s.apply(&delete(1, 3))), "wrong level");
        // A partly valid edit changes nothing either.
        let mut half = counters(1, 50);
        half.new_files.push((0, meta(3)));
        assert!(is_corrupt(s.apply(&half)));
        assert_eq!(s, before);
    }

    #[test]
    fn check_complete_rules() {
        let mut s = ManifestState::default();
        assert!(is_corrupt(s.check_complete()), "nothing set");
        s.apply(&counters(5, 10)).unwrap();
        s.check_complete().unwrap();
        s.apply(&add(0, 10)).unwrap();
        assert!(is_corrupt(s.check_complete()), "table number >= next");

        let mut s = ManifestState::default();
        s.apply(&counters(10, 10)).unwrap();
        assert!(is_corrupt(s.check_complete()), "log_number >= next");
    }

    #[test]
    fn counters_must_be_in_range() {
        let mut s = ManifestState::default();
        s.apply(&VersionEdit {
            last_sequence: Some(MAX_SEQNO + 1),
            ..counters(1, 10)
        })
        .unwrap();
        assert!(is_corrupt(s.check_complete()), "last_sequence past 56 bits");

        let mut s = ManifestState::default();
        s.apply(&counters(1, MAX_FILE_NUMBER + 1)).unwrap();
        assert!(
            is_corrupt(s.check_complete()),
            "next_file_number past the cap"
        );

        let mut s = ManifestState::default();
        s.apply(&VersionEdit {
            last_sequence: Some(MAX_SEQNO),
            ..counters(1, MAX_FILE_NUMBER)
        })
        .unwrap();
        s.check_complete().unwrap();
    }

    #[test]
    fn snapshot_replays_to_same_state() {
        let mut s = ManifestState::default();
        for e in [
            counters(2, 20),
            add(0, 5),
            add(0, 7),
            add(3, 9),
            delete(0, 5),
        ] {
            s.apply(&e).unwrap();
        }
        let mut again = ManifestState::default();
        again.apply(&s.snapshot()).unwrap();
        assert_eq!(again, s);
    }
}
