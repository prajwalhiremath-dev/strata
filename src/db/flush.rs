//! Writing a memtable out as an L0 table.

use std::path::Path;
use std::sync::Arc;

use super::files::{log_name, table_name};
use super::{DbInner, ReadState, Writer};
use crate::Result;
use crate::fs::FileSystem;
use crate::memtable::Memtable;
use crate::sstable::{Table, TableBuilder, TableOptions};
use crate::version::manifest::delete_obsolete_files;
use crate::version::set::TableFile;
use crate::version::{FileMeta, VersionEdit};
use crate::wal::WalWriter;

/// Build table `number` from every version in `mem`:
///
/// 1. write `{number}.sst`
/// 2. `finish`, which syncs the file's contents
/// 3. sync the directory, so the file's *name* is durable too
///
/// The table is not live yet: only a manifest edit naming it makes it live.
/// Until that edit is synced, the file is an orphan the next open deletes,
/// so a crash mid-write is harmless and no temporary name is needed. Step 3
/// must still come before that edit, or a crash could keep the edit and
/// lose the file it names.
pub(crate) fn write_table(
    fs: &dyn FileSystem,
    dir: &Path,
    number: u64,
    mem: &Memtable,
    opts: &TableOptions,
) -> Result<Arc<TableFile>> {
    let entries = mem.entries();
    debug_assert!(!entries.is_empty(), "never write an empty table");
    let path = dir.join(table_name(number));

    let mut builder = TableBuilder::new(fs.create(&path)?, opts.clone())?;
    for (key, value) in &entries {
        builder.add(&key.encode(), value)?;
    }
    let meta = builder.finish()?;
    fs.sync_dir(dir)?;
    Ok(Arc::new(TableFile {
        table: Arc::new(Table::open(fs.open_random(&path)?)?),
        meta: FileMeta {
            number,
            file_size: meta.file_size,
            smallest: meta.smallest,
            largest: meta.largest,
        },
    }))
}

/// Flush the current memtable, with the writer lock held (`w`):
///
/// 1. create a new log and sync the directory, so its name is durable before
///    any write is synced into it;
/// 2. **rotate**: the memtable becomes `imm` and an empty one takes its place
///    (readers now search both), and writes go to the new log;
/// 3. write `imm` to a table ([`write_table`]);
/// 4. append `{add the table to L0, log_number = the new log}` to the
///    manifest and sync it. **This is the commit point**: from here on the
///    table is live and the old log is a leftover;
/// 5. **publish**: the new version joins the read state and `imm` goes away;
/// 6. delete obsolete files, the old log among them.
///
/// Any failure poisons the writer: the in-memory state may no longer match
/// the files. `imm` stays readable until a version replaces it, so reads
/// keep working.
///
/// Then, with automatic compaction on, compact while some level is over
/// its target ([`super::compact::maybe_compact`]). A compaction that fails
/// before its commit point returns its error without poisoning.
pub(crate) fn flush_locked(inner: &DbInner, w: &mut Writer) -> Result<()> {
    let result = flush_steps(inner, w);
    if let Err(e) = &result {
        w.poisoned = Some(format!("flush failed: {e}"));
    }
    result?;
    super::compact::maybe_compact(inner, w)
}

fn flush_steps(inner: &DbInner, w: &mut Writer) -> Result<()> {
    let (fs, dir) = (inner.fs.as_ref(), inner.dir.as_path());

    let new_log = w.versions.new_file_number();
    let wal = WalWriter::new(fs.create(&dir.join(log_name(new_log)))?);
    fs.sync_dir(dir)?;

    let imm = {
        let mut state = inner.state.write();
        let imm = state.mem.clone();
        *state = Arc::new(ReadState {
            mem: Arc::new(Memtable::new()),
            imm: Some(imm.clone()),
            version: state.version.clone(),
        });
        imm
    };
    w.wal = wal;
    w.writes_since_sync = 0;

    let number = w.versions.new_file_number();
    let table = write_table(fs, dir, number, &imm, &inner.options.table)?;
    w.stats.flush_bytes += table.meta.file_size;

    let edit = VersionEdit {
        log_number: Some(new_log),
        next_file_number: w.versions.state().next_file_number,
        // Everything in `imm`, and so everything before it: the writer lock
        // is held, so no write has gone into the new log yet.
        last_sequence: Some(w.last_seqno),
        new_files: vec![(0, table.meta.clone())],
        ..Default::default()
    };
    let version = w.versions.log_and_apply(edit, vec![table])?;
    w.versions
        .rotate_if_needed(fs, dir, inner.options.max_manifest_size)?;

    {
        let mut state = inner.state.write();
        *state = Arc::new(ReadState {
            mem: state.mem.clone(),
            imm: None,
            version,
        });
    }

    let live = w.versions.live_tables();
    delete_obsolete_files(
        fs,
        dir,
        w.versions.log_number(),
        w.versions.manifest_number(),
        &live,
    )
}
