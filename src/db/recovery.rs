//! What `open` does before the database accepts reads and writes.
//!
//! 1. Read `CURRENT`. Without one, this is a new database: write
//!    `MANIFEST-000001` and point `CURRENT` at it **before** any log exists
//!    (see [`bootstrap`]).
//! 2. Replay the manifest's edits into a [`ManifestState`].
//! 3. Open every table it lists.
//! 4. Replay the logs numbered `>= log_number` into a fresh memtable. Logs
//!    below `log_number` are fully in tables; they are leftovers.
//! 5. If anything was replayed, write it to a new table.
//! 6. Create a new, empty log.
//! 7. Write a new manifest whose one edit is a snapshot of everything.
//! 8. Point `CURRENT` at it. **This is the commit point.**
//! 9. Delete obsolete files: old logs and manifests, unlisted tables.
//!
//! A crash before step 8 leaves the old `CURRENT`, which still names the old
//! manifest and the old logs, untouched: the next open does the same work
//! again, and the files steps 5–7 created are orphans it deletes. A crash
//! after step 8 leaves only leftovers.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use super::ReadState;
use super::files::{FileKind, log_name, manifest_name, parse_file_name, table_name};
use super::flush::write_table;
use crate::batch::WriteBatch;
use crate::fs::FileSystem;
use crate::key::{MAX_SEQNO, SeqNo};
use crate::memtable::Memtable;
use crate::options::Options;
use crate::sstable::Table;
use crate::version::manifest::{
    create_manifest, delete_obsolete_files, read_current, read_manifest, write_current,
};
use crate::version::set::{TableFile, Version, VersionSet};
use crate::version::state::ManifestState;
use crate::version::{FileMeta, VersionEdit};
use crate::wal::{WalEnd, WalWriter, read_records};
use crate::{Error, Result};

const MAX_FILE_NUMBER: u64 = 1 << 48;

/// Everything `open` needs to build the `Db`.
pub(crate) struct Recovered {
    pub(crate) state: ReadState,
    pub(crate) wal: WalWriter,
    pub(crate) versions: VersionSet,
    pub(crate) last_seqno: SeqNo,
}

pub(crate) fn recover(fs: &dyn FileSystem, dir: &Path, options: &Options) -> Result<Recovered> {
    let manifest_number = match read_current(fs, dir)? {
        Some(n) => n,
        None => {
            // No CURRENT is only a new database if nothing was ever written:
            // a log or table without CURRENT means CURRENT was lost (or the
            // directory is from milestone 4), and starting over would
            // silently discard that data.
            let has_data = fs.list(dir)?.iter().any(|name| {
                matches!(
                    parse_file_name(name),
                    Some((_, FileKind::Log | FileKind::Table))
                )
            });
            if has_data {
                return Err(Error::Corruption(
                    "CURRENT is missing, but the directory holds logs or tables".into(),
                ));
            }
            bootstrap(fs, dir)?
        }
    };
    let names: BTreeSet<String> = fs.list(dir)?.into_iter().collect();
    let manifest = manifest_name(manifest_number);
    if !names.contains(&manifest) {
        return Err(Error::Corruption(format!(
            "CURRENT names {manifest}, which doesn't exist"
        )));
    }
    let mut state = ManifestState::default();
    for edit in read_manifest(fs, &dir.join(&manifest))? {
        state.apply(&edit)?;
    }
    state.check_complete()?;
    let log_number = state.log_number.unwrap_or(0);
    let last_sequence = state.last_sequence.unwrap_or(0);

    // The next number is above everything in the directory, not just above
    // the manifest's counter: an open that crashed before its commit point
    // leaves orphans numbered past that counter.
    let mut next_file_number = state.next_file_number.unwrap_or(1);
    let mut logs = Vec::new();
    for name in &names {
        let Some((number, kind)) = parse_file_name(name) else {
            continue;
        };
        // A flush a microsecond for a century uses about 2^42 numbers, so
        // anything this large was not written by strata, and the cap leaves
        // room for `+ 1` everywhere without overflow checks.
        if number > MAX_FILE_NUMBER {
            return Err(Error::Corruption(format!("{name}: file number too large")));
        }
        next_file_number = next_file_number.max(number + 1);
        if kind == FileKind::Log && number >= log_number {
            logs.push((number, name.clone()));
        }
    }
    logs.sort();
    // The log the manifest calls current always exists: every edit naming
    // it is synced after the log's name is durable, and it's deleted only
    // once a later edit names a newer one. If it's gone, the manifest lost
    // an edit, most likely a damaged last record that looked like a torn
    // write, and the data that edit made live would be silently dropped.
    if log_number > 0 && !names.contains(&log_name(log_number)) {
        return Err(Error::Corruption(format!(
            "{}: the log the manifest names as current is missing (a lost manifest edit?)",
            log_name(log_number)
        )));
    }

    let mut tables = Vec::new();
    for (_, meta) in state.snapshot().new_files {
        tables.push(open_listed_table(fs, dir, &names, meta, last_sequence)?);
    }

    let mem = Memtable::new();
    let replayed_max = replay(fs, dir, &logs, &mem, last_sequence, options)?;
    let mut take_number = || {
        let n = next_file_number;
        next_file_number += 1;
        n
    };

    let mut flushed = VersionEdit::default();
    if !mem.is_empty() {
        let table = write_table(fs, dir, take_number(), &mem, &options.table)?;
        flushed.new_files.push((0, table.meta.clone()));
        tables.push(table);
    }
    let new_log = take_number();
    let wal = WalWriter::new(fs.create(&dir.join(log_name(new_log)))?);
    let new_manifest = take_number();
    flushed.log_number = Some(new_log);
    flushed.next_file_number = Some(next_file_number);
    flushed.last_sequence = Some(last_sequence.max(replayed_max));
    state.apply(&flushed)?;

    // Its name, the new log's and the new table's become durable in
    // `write_current`'s first directory sync, before `CURRENT` names them.
    let manifest = create_manifest(fs, dir, new_manifest, &state.snapshot())?;
    write_current(fs, dir, new_manifest)?;

    let version = Version::default().apply(&state.snapshot(), &tables);
    let last_seqno = state.last_sequence.unwrap_or(0);
    let mut versions = VersionSet::new(state, version, manifest, new_manifest);
    delete_obsolete_files(fs, dir, new_log, new_manifest, &versions.live_tables())?;

    Ok(Recovered {
        state: ReadState {
            mem: Arc::new(Memtable::new()),
            imm: None,
            version: versions.current(),
        },
        wal,
        versions,
        last_seqno,
    })
}

/// Open a table the manifest lists, checking it's the file the manifest
/// means: present, the recorded size, and no entry newer than the manifest's
/// last sequence number.
fn open_listed_table(
    fs: &dyn FileSystem,
    dir: &Path,
    names: &BTreeSet<String>,
    meta: FileMeta,
    last_sequence: SeqNo,
) -> Result<Arc<TableFile>> {
    let name = table_name(meta.number);
    if !names.contains(&name) {
        return Err(Error::Corruption(format!(
            "{name}: listed in the manifest but missing"
        )));
    }
    let file = fs.open_random(&dir.join(&name))?;
    let size = file.size()?;
    if size != meta.file_size {
        return Err(Error::Corruption(format!(
            "{name}: size {size} bytes, but the manifest says {}",
            meta.file_size
        )));
    }
    let table = Table::open(file)?;
    if table.max_seqno() > last_sequence {
        return Err(Error::Corruption(format!(
            "{name}: holds seqno {} past the manifest's last sequence {last_sequence}",
            table.max_seqno()
        )));
    }
    Ok(Arc::new(TableFile { table, meta }))
}

/// Create a new database's first manifest and `CURRENT`, and nothing else:
/// no log exists until `CURRENT` is durable. So a directory with a log but
/// no `CURRENT` can only mean `CURRENT` was lost, never a crash during the
/// very first open.
fn bootstrap(fs: &dyn FileSystem, dir: &Path) -> Result<u64> {
    let first = VersionEdit {
        log_number: Some(0),
        next_file_number: Some(2),
        last_sequence: Some(0),
        ..Default::default()
    };
    create_manifest(fs, dir, 1, &first)?;
    write_current(fs, dir, 1)?;
    Ok(1)
}

/// Replay `logs` (sorted by number) into `mem`; returns the highest sequence
/// number replayed.
///
/// Every log here is numbered `>= log_number`, so none of its entries can be
/// in a table yet: each flush records `last_sequence` (everything in its
/// table and before) together with the number of the log it switched to, and
/// later writes go into that log with higher seqnos. An entry at or below
/// `last_sequence` would mean the manifest and the logs disagree.
fn replay(
    fs: &dyn FileSystem,
    dir: &Path,
    logs: &[(u64, String)],
    mem: &Memtable,
    last_sequence: SeqNo,
    options: &Options,
) -> Result<SeqNo> {
    let mut max_seqno = 0;
    for (_, name) in logs {
        let buf = fs.read(&dir.join(name))?;
        let (records, end) = read_records(&buf);
        for record in records {
            // The CRC matched, so undecodable contents are real corruption.
            let (first, batch) = WriteBatch::decode(&record)?;
            let in_range = first >= 1
                && first
                    .checked_add(batch.len() as u64)
                    .is_some_and(|end| end - 1 <= MAX_SEQNO);
            if !in_range {
                return Err(Error::Corruption(format!(
                    "{name}: batch with out-of-range sequence number {first}"
                )));
            }
            if first <= last_sequence {
                return Err(Error::Corruption(format!(
                    "{name}: log entry {first} already covered by the manifest \
                     (last sequence {last_sequence})"
                )));
            }
            for (i, op) in batch.ops.iter().enumerate() {
                let seqno = first + i as u64;
                super::apply(mem, seqno, op);
                max_seqno = max_seqno.max(seqno);
            }
        }
        match end {
            // A torn tail is what a crash mid-write looks like: fine.
            WalEnd::Clean | WalEnd::TornTail { .. } => {}
            WalEnd::Corrupt { offset } if options.paranoid_checks => {
                return Err(Error::Corruption(format!(
                    "{name}: damaged record at offset {offset} followed by valid records"
                )));
            }
            // Point-in-time recovery: keep what came before the damage and
            // ignore everything after it, in this log and later ones.
            WalEnd::Corrupt { .. } => break,
        }
    }
    Ok(max_seqno)
}
