//! Choosing what to compact: level scores and input selection.
//!
//! - **Scores.** L0: tables / `l0_trigger`. L1–L5: bytes / target. The
//!   last level is never a source. The highest score >= 1 wins; on a tie,
//!   the lower level.
//! - **L0 source:** every L0 table. L0 tables overlap, so taking only some
//!   could leave an older version of a key above a newer one that moved
//!   down.
//! - **Level >= 1 source:** one table, round-robin from the level's
//!   pointer, grown to any neighbour sharing a boundary user key, so a key
//!   whose versions straddle two tables moves down whole.
//! - **Target:** every table one level down whose user-key range overlaps
//!   the sources', by user key, inclusive.

use std::sync::Arc;

use super::Compaction;
use crate::key::{compare_encoded, user_key};
use crate::options::CompactionOptions;
use crate::version::NUM_LEVELS;
use crate::version::set::{TableFile, Version};

/// How far over its target `level` is (>= 1 means it needs compacting).
pub(crate) fn score(v: &Version, opts: &CompactionOptions, level: usize) -> f64 {
    match level {
        0 => v.files(0).len() as f64 / opts.l0_trigger as f64,
        l if l < NUM_LEVELS - 1 => v.level_bytes(l) as f64 / opts.target(l) as f64,
        _ => 0.0,
    }
}

/// The compaction the version needs most, or `None` if every level is
/// within its target. `pointers[l]` is the largest key of level `l`'s last
/// compaction (empty: start from the first table).
pub(crate) fn pick(
    v: &Version,
    opts: &CompactionOptions,
    pointers: &[Vec<u8>; NUM_LEVELS],
) -> Option<Compaction> {
    let mut best: Option<(usize, f64)> = None;
    for level in 0..NUM_LEVELS - 1 {
        let s = score(v, opts, level);
        if s >= 1.0 && best.is_none_or(|(_, b)| s > b) {
            best = Some((level, s));
        }
    }
    let (level, _) = best?;
    let sources = if level == 0 {
        v.files(0).to_vec()
    } else {
        one_with_neighbours(v.files(level), &pointers[level])
    };
    let targets = overlapping(v.files(level + 1), &sources);
    let trivial_move = level >= 1 && sources.len() == 1 && targets.is_empty();
    Some(Compaction {
        level,
        inputs: [sources, targets],
        trivial_move,
    })
}

/// All of `level` with its overlap one level down; never a trivial move.
/// `None` if `level` is empty or the last level.
pub(crate) fn whole_level(v: &Version, level: usize) -> Option<Compaction> {
    if level >= NUM_LEVELS - 1 || v.files(level).is_empty() {
        return None;
    }
    let sources = v.files(level).to_vec();
    let targets = overlapping(v.files(level + 1), &sources);
    Some(Compaction {
        level,
        inputs: [sources, targets],
        trivial_move: false,
    })
}

/// The first table after `pointer` (wrapping), grown to the neighbours
/// that share a boundary user key with it.
fn one_with_neighbours(files: &[Arc<TableFile>], pointer: &[u8]) -> Vec<Arc<TableFile>> {
    let start = if pointer.is_empty() {
        0
    } else {
        files
            .iter()
            .position(|t| compare_encoded(&t.meta.smallest, pointer).is_gt())
            .unwrap_or(0)
    };
    grow(files, start, start)
}

/// `files[lo..=hi]` grown while a neighbour shares a boundary user key with
/// the run: a key whose versions straddle two tables must move as a whole.
fn grow(files: &[Arc<TableFile>], mut lo: usize, mut hi: usize) -> Vec<Arc<TableFile>> {
    while lo > 0 && user_key(&files[lo - 1].meta.largest) == user_key(&files[lo].meta.smallest) {
        lo -= 1;
    }
    while hi + 1 < files.len()
        && user_key(&files[hi].meta.largest) == user_key(&files[hi + 1].meta.smallest)
    {
        hi += 1;
    }
    files[lo..=hi].to_vec()
}

/// Tables of `files` (one level >= 1, sorted, disjoint) whose user-key range
/// overlaps the sources' (inclusive), grown to boundary-sharing
/// neighbours. Without the growth, a target table ending in a tombstone
/// could be merged while its neighbour holding the older version stays
/// behind; the merge would drop the tombstone (nothing deeper holds the
/// key) and uncover that older version.
fn overlapping(files: &[Arc<TableFile>], sources: &[Arc<TableFile>]) -> Vec<Arc<TableFile>> {
    let Some(lo) = sources.iter().map(|t| user_key(&t.meta.smallest)).min() else {
        return Vec::new();
    };
    let hi = sources
        .iter()
        .map(|t| user_key(&t.meta.largest))
        .max()
        .expect("non-empty");
    let hits: Vec<usize> = (0..files.len())
        .filter(|&i| {
            user_key(&files[i].meta.smallest) <= hi && user_key(&files[i].meta.largest) >= lo
        })
        .collect();
    match (hits.first(), hits.last()) {
        (Some(&first), Some(&last)) => grow(files, first, last),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::SimFs;
    use crate::key::{InternalKey, ValueKind};
    use crate::options::CompactionOptions;
    use crate::version::NUM_LEVELS;
    use crate::version::set::testutil::{build_table, version_of};
    use crate::version::set::{TableFile, Version};
    use std::sync::Arc;

    /// Table `#n` holding `keys` (user key, seqno), all puts.
    fn t(fs: &SimFs, n: u64, keys: &[(&str, u64)]) -> Arc<TableFile> {
        let entries: Vec<_> = keys
            .iter()
            .map(|(k, s)| {
                (
                    InternalKey::new(k.as_bytes(), *s, ValueKind::Put).encode(),
                    b"value".to_vec(),
                )
            })
            .collect();
        build_table(fs, n, &entries)
    }

    fn opts(l0_trigger: usize, level1_size: u64, level_multiplier: u64) -> CompactionOptions {
        CompactionOptions {
            l0_trigger,
            level1_size,
            level_multiplier,
            ..Default::default()
        }
    }

    fn no_pointers() -> [Vec<u8>; NUM_LEVELS] {
        Default::default()
    }

    fn numbers(files: &[Arc<TableFile>]) -> Vec<u64> {
        files.iter().map(|t| t.meta.number).collect()
    }

    fn levels(l: Vec<Vec<Arc<TableFile>>>) -> Version {
        let mut l = l;
        l.resize(NUM_LEVELS, Vec::new());
        version_of(l)
    }

    #[test]
    fn targets_grow_by_multiplier() {
        let o = opts(4, 1000, 10);
        assert_eq!(o.target(1), 1000);
        assert_eq!(o.target(2), 10_000);
        assert_eq!(o.target(3), 100_000);
        let huge = opts(4, 1000, u64::MAX);
        assert_eq!(huge.target(6), u64::MAX, "saturates, never panics");
    }

    #[test]
    fn nothing_to_do() {
        let fs = SimFs::new();
        let l0 = vec![
            t(&fs, 3, &[("a", 3)]),
            t(&fs, 2, &[("a", 2)]),
            t(&fs, 1, &[("a", 1)]),
        ];
        let v = levels(vec![l0]);
        assert!(pick(&v, &opts(4, u64::MAX, 10), &no_pointers()).is_none());
    }

    #[test]
    fn l0_takes_all_and_overlap() {
        let fs = SimFs::new();
        let l0 = vec![
            t(&fs, 11, &[("a", 20), ("c", 21)]),
            t(&fs, 12, &[("b", 22), ("f", 23)]),
        ];
        let l1 = vec![
            t(&fs, 1, &[("a", 1), ("b", 2)]),
            t(&fs, 2, &[("c", 3), ("d", 4)]),
            t(&fs, 3, &[("g", 5), ("h", 6)]),
        ];
        let v = levels(vec![l0, l1]);
        let c = pick(&v, &opts(2, u64::MAX, 10), &no_pointers()).expect("L0 is full");
        assert_eq!(c.level, 0);
        let mut src = numbers(&c.inputs[0]);
        src.sort();
        assert_eq!(src, vec![11, 12]);
        assert_eq!(numbers(&c.inputs[1]), vec![1, 2]);
        assert!(!c.trivial_move);
    }

    #[test]
    fn highest_score_wins() {
        let fs = SimFs::new();
        let l0 = (0..4).map(|i| t(&fs, 20 + i, &[("a", 20 + i)])).collect();
        let l1 = vec![t(&fs, 1, &[("b", 1)])];
        let mut v = levels(vec![l0, l1]);
        let l1_bytes = v.level_bytes(1);
        // L0: 4 tables / trigger 2 = 2.0. L1: about 3.0.
        let o = opts(2, l1_bytes / 3, u64::MAX);
        assert!(score(&v, &o, 0) == 2.0 && score(&v, &o, 1) >= 3.0);
        let c = pick(&v, &o, &no_pointers()).unwrap();
        assert_eq!(c.level, 1);
        // On a tie, the lower level.
        let o = opts(2, l1_bytes / 2, u64::MAX);
        if score(&v, &o, 1) == 2.0 {
            assert_eq!(pick(&v, &o, &no_pointers()).unwrap().level, 0);
        }
        v = levels(vec![]);
        assert!(pick(&v, &o, &no_pointers()).is_none());
    }

    #[test]
    fn pointer_round_robin() {
        let fs = SimFs::new();
        let l1 = vec![
            t(&fs, 1, &[("a", 1)]),
            t(&fs, 2, &[("b", 2)]),
            t(&fs, 3, &[("c", 3)]),
        ];
        let v = levels(vec![vec![], l1]);
        let o = opts(4, 1, u64::MAX);
        let mut pointers = no_pointers();
        let mut picked = Vec::new();
        for _ in 0..4 {
            let c = pick(&v, &o, &pointers).unwrap();
            assert_eq!(c.level, 1);
            picked.push(numbers(&c.inputs[0]));
            pointers[1] = c.inputs[0].last().unwrap().meta.largest.clone();
        }
        assert_eq!(picked, vec![vec![1], vec![2], vec![3], vec![1]]);
    }

    #[test]
    fn pick_expands_straddling_source() {
        let fs = SimFs::new();
        let a = t(&fs, 1, &[("a", 3), ("k", 9), ("k", 7)]);
        let b = t(&fs, 2, &[("k", 5), ("m", 1)]);
        let c = t(&fs, 3, &[("x", 1)]);
        let pointer_before_b = a.meta.smallest.clone();
        let v = levels(vec![vec![], vec![a, b, c]]);
        let o = opts(4, 1, u64::MAX);
        let from_a = pick(&v, &o, &no_pointers()).unwrap();
        assert_eq!(numbers(&from_a.inputs[0]), vec![1, 2], "picking A takes B");
        let mut pointers = no_pointers();
        pointers[1] = pointer_before_b;
        let from_b = pick(&v, &o, &pointers).unwrap();
        assert_eq!(numbers(&from_b.inputs[0]), vec![1, 2], "picking B takes A");
        assert!(!from_b.trivial_move);
    }

    #[test]
    fn target_overlap_is_by_user_key() {
        let fs = SimFs::new();
        let src = t(&fs, 1, &[("c", 9), ("k", 5)]);
        let older_k = t(&fs, 2, &[("k", 3), ("m", 1)]);
        let far = t(&fs, 3, &[("x", 1)]);
        let v = levels(vec![vec![], vec![src], vec![older_k, far]]);
        let c = pick(&v, &opts(4, 1, 1_000_000), &no_pointers()).unwrap();
        assert_eq!(c.level, 1);
        assert_eq!(
            numbers(&c.inputs[1]),
            vec![2],
            "k@3 sorts after k@5, but holds an older version of k"
        );
    }

    /// The target level's own straddle: X ends with a tombstone for m and Y
    /// holds an older m. Taking X without Y would let the merge drop the
    /// tombstone (nothing deeper) and uncover Y's m@5.
    #[test]
    fn target_expands_straddling_neighbour() {
        let fs = SimFs::new();
        let src = t(&fs, 1, &[("c", 9), ("j", 9)]);
        let x = build_table(
            &fs,
            2,
            &[
                (
                    InternalKey::new(b"h", 1, ValueKind::Put).encode(),
                    b"v".to_vec(),
                ),
                (
                    InternalKey::new(b"m", 7, ValueKind::Delete).encode(),
                    Vec::new(),
                ),
            ],
        );
        let y = t(&fs, 3, &[("m", 5), ("z", 1)]);
        let v = levels(vec![vec![], vec![src], vec![x, y]]);
        let c = pick(&v, &opts(4, 1, 1_000_000), &no_pointers()).unwrap();
        assert_eq!(c.level, 1);
        assert_eq!(numbers(&c.inputs[1]), vec![2, 3], "Y shares m with X");
        let w = whole_level(&v, 1).unwrap();
        assert_eq!(numbers(&w.inputs[1]), vec![2, 3]);
    }

    #[test]
    fn trivial_move_when_no_overlap() {
        let fs = SimFs::new();
        let v = levels(vec![vec![], vec![t(&fs, 1, &[("a", 1)])]]);
        let c = pick(&v, &opts(4, 1, u64::MAX), &no_pointers()).unwrap();
        assert!(c.trivial_move);
        let v = levels(vec![vec![t(&fs, 2, &[("a", 2)])]]);
        let c = pick(&v, &opts(1, u64::MAX, 10), &no_pointers()).unwrap();
        assert_eq!(c.level, 0);
        assert!(!c.trivial_move, "an L0 source is always rewritten");
    }

    #[test]
    fn whole_level_takes_everything() {
        let fs = SimFs::new();
        let l1 = vec![
            t(&fs, 1, &[("a", 1)]),
            t(&fs, 2, &[("c", 2)]),
            t(&fs, 3, &[("e", 3)]),
        ];
        let l2 = vec![t(&fs, 4, &[("b", 0)]), t(&fs, 5, &[("z", 0)])];
        let v = levels(vec![vec![], l1, l2]);
        let c = whole_level(&v, 1).unwrap();
        assert_eq!(numbers(&c.inputs[0]), vec![1, 2, 3]);
        assert_eq!(numbers(&c.inputs[1]), vec![4]);
        assert!(!c.trivial_move);
        let single = levels(vec![vec![], vec![t(&fs, 6, &[("q", 1)])]]);
        assert!(!whole_level(&single, 1).unwrap().trivial_move);
        assert!(whole_level(&v, 0).is_none(), "empty level");
        assert!(whole_level(&v, NUM_LEVELS - 1).is_none(), "nothing below");
    }
}
