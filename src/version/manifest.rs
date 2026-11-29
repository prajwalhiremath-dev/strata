//! The manifest and `CURRENT` files, and deleting files nothing needs.
//!
//! - A manifest is a log of [`VersionEdit`]s in the WAL record format
//!   (chapter 02): 32 KiB blocks and a CRC per fragment. A crash mid-append
//!   leaves a torn tail, which is ignored: that edit was never synced, so
//!   nothing relied on it.
//! - `CURRENT` holds the live manifest's name. It is replaced by writing
//!   `CURRENT.tmp` and renaming it over `CURRENT`, so a reader sees the old
//!   name or the new one, never half of either.

use std::collections::BTreeSet;
use std::path::Path;

use super::VersionEdit;
use crate::db::files::{CURRENT, CURRENT_TMP, FileKind, manifest_name, parse_file_name};
use crate::fs::FileSystem;
use crate::wal::{WalEnd, WalWriter, read_records, record_start_anywhere_after};
use crate::{Error, Result};

/// Every complete edit in the manifest at `path`, in order.
///
/// A torn tail is ignored. Damage followed by a valid record is
/// `Corruption` whatever `paranoid_checks` says: unlike a log, the manifest
/// can't be cut short safely, because a later edit may be the one that made
/// a table live.
///
/// The WAL reader only looks for valid records in *later blocks*, and a
/// whole manifest usually fits in one 32 KiB block. But a manifest is synced
/// after every edit, so only its last edit can be torn: any valid record
/// start after the damage, anywhere, means the damage is real.
pub fn read_manifest(fs: &dyn FileSystem, path: &Path) -> Result<Vec<VersionEdit>> {
    let buf = fs.read(path)?;
    let (records, end) = read_records(&buf);
    let damaged_at = match end {
        WalEnd::Clean => None,
        WalEnd::Corrupt { offset } => Some(offset),
        WalEnd::TornTail { offset } => record_start_anywhere_after(&buf, offset).then_some(offset),
    };
    if let Some(offset) = damaged_at {
        return Err(Error::Corruption(format!(
            "{}: damaged record at offset {offset} followed by valid records",
            path.display()
        )));
    }
    records.iter().map(|r| VersionEdit::decode(r)).collect()
}

/// The live manifest's number, or `None` if there is no `CURRENT`.
pub(crate) fn read_current(fs: &dyn FileSystem, dir: &Path) -> Result<Option<u64>> {
    if !fs.list(dir)?.iter().any(|n| n == CURRENT) {
        return Ok(None);
    }
    let bytes = fs.read(&dir.join(CURRENT))?;
    let bad = || Error::Corruption(format!("CURRENT: unexpected contents {bytes:?}"));
    let text = std::str::from_utf8(&bytes).map_err(|_| bad())?;
    let name = text.strip_suffix('\n').ok_or_else(bad)?;
    match parse_file_name(name) {
        Some((n, FileKind::Manifest)) if manifest_name(n) == name => Ok(Some(n)),
        _ => Err(bad()),
    }
}

/// Point `CURRENT` at `MANIFEST-{manifest_number}`. This is how an open
/// commits. The order matters:
///
/// 1. write `CURRENT.tmp`
/// 2. sync it, so the rename can never expose an empty or partial file
/// 3. sync the directory, so everything the new manifest names (the
///    manifest itself, the new log, any new table) is durable *before*
///    `CURRENT` can name it
/// 4. rename `CURRENT.tmp` over `CURRENT`
/// 5. sync the directory, so the rename itself is durable
///
/// Without step 3 a crash could keep the rename but lose the new
/// manifest's name, and `CURRENT` would point at nothing.
pub(crate) fn write_current(fs: &dyn FileSystem, dir: &Path, manifest_number: u64) -> Result<()> {
    let tmp = dir.join(CURRENT_TMP);
    {
        let mut f = fs.create(&tmp)?;
        f.append(format!("{}\n", manifest_name(manifest_number)).as_bytes())?;
        f.sync()?;
    }
    fs.sync_dir(dir)?;
    fs.rename(&tmp, &dir.join(CURRENT))?;
    fs.sync_dir(dir)?;
    Ok(())
}

/// Create `MANIFEST-{number}` holding one edit, `snapshot`, and sync its
/// contents. Its *name* becomes durable in [`write_current`]'s step 3.
pub(crate) fn create_manifest(
    fs: &dyn FileSystem,
    dir: &Path,
    number: u64,
    snapshot: &VersionEdit,
) -> Result<WalWriter> {
    let mut w = WalWriter::new(fs.create(&dir.join(manifest_name(number)))?);
    w.add_record(&snapshot.encode())?;
    w.sync()?;
    Ok(w)
}

/// Delete every file the database no longer needs:
///
/// - logs numbered below `log_number` (fully in tables);
/// - manifests other than `MANIFEST-{manifest_number}`;
/// - `CURRENT.tmp`;
/// - tables not in `live_tables`.
///
/// No directory sync: if a removal is lost in a crash, the next open finds
/// the file obsolete again and removes it then.
pub(crate) fn delete_obsolete_files(
    fs: &dyn FileSystem,
    dir: &Path,
    log_number: u64,
    manifest_number: u64,
    live_tables: &BTreeSet<u64>,
) -> Result<()> {
    for name in fs.list(dir)? {
        let obsolete = match parse_file_name(&name) {
            Some((n, FileKind::Log)) => n < log_number,
            Some((n, FileKind::Manifest)) => n != manifest_number,
            Some((n, FileKind::Table)) => !live_tables.contains(&n),
            None => name == CURRENT_TMP,
        };
        if obsolete {
            fs.remove(&dir.join(&name))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::files::{log_name, table_name};
    use crate::fs::SimFs;

    fn dir() -> &'static Path {
        Path::new("/db")
    }

    fn new_fs() -> SimFs {
        let fs = SimFs::new();
        fs.create_dir_all(dir()).unwrap();
        fs
    }

    fn edit(n: u64) -> VersionEdit {
        VersionEdit {
            log_number: Some(n),
            ..Default::default()
        }
    }

    fn is_corrupt<T: std::fmt::Debug>(r: Result<T>) -> bool {
        matches!(r, Err(Error::Corruption(_)))
    }

    /// A manifest with edits 1, 2, 3, fully synced.
    fn three_edits(fs: &SimFs) -> std::path::PathBuf {
        let mut w = create_manifest(fs, dir(), 4, &edit(1)).unwrap();
        w.add_record(&edit(2).encode()).unwrap();
        w.add_record(&edit(3).encode()).unwrap();
        w.sync().unwrap();
        fs.sync_dir(dir()).unwrap();
        dir().join(manifest_name(4))
    }

    #[test]
    fn manifest_round_trip() {
        let fs = new_fs();
        let path = three_edits(&fs);
        assert_eq!(
            read_manifest(&fs, &path).unwrap(),
            vec![edit(1), edit(2), edit(3)]
        );
    }

    #[test]
    fn torn_tail_ignored() {
        let fs = new_fs();
        let path = three_edits(&fs);
        // Half of a fourth record: a header promising more bytes than follow.
        let mut torn = fs.read(&path).unwrap();
        torn.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 50, 0, 1, 1, 2]);
        fs.create(&path).unwrap().append(&torn).unwrap();
        assert_eq!(
            read_manifest(&fs, &path).unwrap(),
            vec![edit(1), edit(2), edit(3)]
        );
    }

    #[test]
    fn mid_file_damage_is_corruption() {
        let fs = new_fs();
        let path = three_edits(&fs);
        fs.corrupt_byte(&path, 8); // inside the first record's payload
        assert!(is_corrupt(read_manifest(&fs, &path)));
    }

    #[test]
    fn damage_to_any_edit_but_the_last_is_corruption() {
        let fs = new_fs();
        let path = three_edits(&fs);
        let len = fs.file_len(&path).unwrap();
        // Each record here is 7 header bytes + 2 payload bytes.
        for offset in 0..len {
            let fs2 = new_fs();
            let p2 = dir().join("m");
            fs2.create(&p2)
                .unwrap()
                .append(&fs.read(&path).unwrap())
                .unwrap();
            fs2.corrupt_byte(&p2, offset);
            let got = read_manifest(&fs2, &p2);
            if offset < 18 {
                assert!(
                    is_corrupt(got),
                    "byte {offset}: an earlier edit was damaged"
                );
            } else {
                // The last record: indistinguishable from a torn write.
                assert_eq!(got.unwrap(), vec![edit(1), edit(2)], "byte {offset}");
            }
        }
    }

    #[test]
    fn bad_edit_is_corruption() {
        let fs = new_fs();
        let mut w = create_manifest(&fs, dir(), 4, &edit(1)).unwrap();
        w.add_record(&[6, 1]).unwrap(); // a valid record holding an unknown tag
        w.sync().unwrap();
        assert!(is_corrupt(read_manifest(
            &fs,
            &dir().join(manifest_name(4))
        )));
    }

    #[test]
    fn current_round_trip() {
        let fs = new_fs();
        assert_eq!(read_current(&fs, dir()).unwrap(), None);
        write_current(&fs, dir(), 7).unwrap();
        assert_eq!(fs.read(&dir().join(CURRENT)).unwrap(), b"MANIFEST-000007\n");
        assert_eq!(read_current(&fs, dir()).unwrap(), Some(7));
        write_current(&fs, dir(), 1_234_567).unwrap();
        assert_eq!(read_current(&fs, dir()).unwrap(), Some(1_234_567));
        assert_eq!(fs.list(dir()).unwrap(), vec![CURRENT.to_string()]);
    }

    #[test]
    fn current_rejects() {
        for bad in [
            &b""[..],
            b"MANIFEST-000007",
            b"MANIFEST-12x\n",
            b"foo\n",
            b"MANIFEST-000007\n\n",
            b"MANIFEST-7\n", // not how strata writes it
            b"\xff\n",
        ] {
            let fs = new_fs();
            let mut f = fs.create(&dir().join(CURRENT)).unwrap();
            f.append(bad).unwrap();
            assert!(is_corrupt(read_current(&fs, dir())), "{bad:?}");
        }
    }

    /// For every step `n` of creating manifest 2 and pointing `CURRENT` at
    /// it, die there and crash (plain, then reordered): `CURRENT` names
    /// manifest 1 or 2, and whichever it names exists.
    #[test]
    fn write_current_crash_points() {
        for n in 0.. {
            assert!(n < 1000, "never finished");
            let mut finished = false;
            for seed in [None, Some(0), Some(1), Some(2), Some(3)] {
                let fs = new_fs();
                create_manifest(&fs, dir(), 1, &edit(1)).unwrap();
                write_current(&fs, dir(), 1).unwrap();
                // The starting point is fully durable on its own, so only the
                // replacement below is under test.
                fs.sync_dir(dir()).unwrap();

                fs.kill_after(n);
                finished = create_manifest(&fs, dir(), 2, &edit(2))
                    .and_then(|_| write_current(&fs, dir(), 2))
                    .is_ok();
                match seed {
                    None => fs.crash(),
                    Some(s) => fs.crash_reordered(n as u64 * 31 + s),
                }

                let current = read_current(&fs, dir()).unwrap();
                assert!(
                    matches!(current, Some(1) | Some(2)),
                    "step {n}: {current:?}"
                );
                let named = dir().join(manifest_name(current.unwrap()));
                assert!(
                    read_manifest(&fs, &named).is_ok_and(|e| !e.is_empty()),
                    "step {n}, seed {seed:?}: CURRENT names a missing or empty manifest"
                );
                if finished {
                    assert_eq!(current, Some(2), "a finished swap survives any crash");
                }
            }
            if finished {
                break;
            }
        }
    }

    #[test]
    fn obsolete_files() {
        let fs = new_fs();
        for name in [
            log_name(3),
            log_name(5),
            manifest_name(4),
            manifest_name(6),
            table_name(1),
            table_name(2),
            CURRENT_TMP.to_string(),
            "LOCK".to_string(),
            CURRENT.to_string(),
        ] {
            fs.create(&dir().join(name)).unwrap();
        }
        delete_obsolete_files(&fs, dir(), 5, 6, &[2].into()).unwrap();
        assert_eq!(
            fs.list(dir()).unwrap(),
            vec![
                "000002.sst",
                "000005.log",
                "CURRENT",
                "LOCK",
                "MANIFEST-000006"
            ]
        );
    }
}
