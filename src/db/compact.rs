//! Running compactions inside the database (chapter 07), with the writer
//! lock held.

use std::sync::Arc;

use super::{DbInner, ReadState, Writer};
use crate::Result;
use crate::compaction::Compaction;
use crate::compaction::pick::pick;
use crate::compaction::run::write_outputs;
use crate::key::compare_encoded;
use crate::version::VersionEdit;
use crate::version::manifest::delete_obsolete_files;

/// While automatic compaction is on and some level is over its target,
/// compact the level that needs it most.
pub(crate) fn maybe_compact(inner: &DbInner, w: &mut Writer) -> Result<()> {
    if !inner.options.compaction.auto {
        return Ok(());
    }
    loop {
        // Bound in its own statement: a temporary in a `while let` condition
        // would live through the body and keep the old version held.
        let picked = pick(
            &w.versions.current(),
            &inner.options.compaction,
            &w.pointers,
        );
        let Some(c) = picked else { return Ok(()) };
        run_compaction(inner, w, c)?;
    }
}

/// Run one compaction:
///
/// 1. write the outputs (each synced), then sync the directory, or for a
///    trivial move, reuse the one input as is;
/// 2. append and sync one manifest edit: delete the inputs, add the
///    outputs. **This is the commit point**;
/// 3. install the new version, keeping `mem` and `imm`;
/// 4. delete obsolete files: inputs no reader's version still names.
///
/// A failure in step 1 changes nothing: the outputs it wrote are removed,
/// the database is not poisoned, and the caller gets the error. A failure
/// from step 2 on poisons, as a failed flush does: the manifest may end in
/// a partial record, or the files may no longer match the version.
pub(crate) fn run_compaction(inner: &DbInner, w: &mut Writer, c: Compaction) -> Result<()> {
    let (fs, dir) = (inner.fs.as_ref(), inner.dir.as_path());
    let version = w.versions.current();
    let out_level = c.level + 1;
    let (new_files, added) = if c.trivial_move {
        let t = c.inputs[0][0].clone();
        (vec![(out_level, t.meta.clone())], vec![t])
    } else {
        // No reader can need a version older than the newest one at or below
        // the last seqno: compaction runs under the writer lock, where every
        // assigned seqno is published, and `read_view` takes its snapshot
        // together with the state it reads.
        let smallest_snapshot = w.last_seqno;
        let versions = &mut w.versions;
        let outputs = write_outputs(
            fs,
            dir,
            &c,
            &version,
            smallest_snapshot,
            &inner.options,
            &mut || versions.new_file_number(),
        )?;
        let metas = outputs
            .iter()
            .map(|t| (out_level, t.meta.clone()))
            .collect();
        (metas, outputs)
    };

    // The old version must not be held past this point: the version set
    // counts every version still held as live, so holding it here would
    // keep the inputs from being deleted.
    drop(version);
    let committed = commit(inner, w, &c, new_files, &added);
    if let Err(e) = &committed {
        w.poisoned = Some(format!("compaction failed: {e}"));
    }
    committed?;

    if c.trivial_move {
        w.stats.trivial_moves += 1;
    } else {
        w.stats.compactions += 1;
        w.stats.compaction_bytes_read += c
            .inputs
            .iter()
            .flatten()
            .map(|t| t.meta.file_size)
            .sum::<u64>();
        w.stats.compaction_bytes_written += added.iter().map(|t| t.meta.file_size).sum::<u64>();
    }
    if let Some(largest) = c.inputs[0]
        .iter()
        .map(|t| &t.meta.largest)
        .max_by(|a, b| compare_encoded(a, b))
    {
        w.pointers[c.level] = largest.clone();
    }
    Ok(())
}

/// Steps 2–4 of [`run_compaction`]. Any error here must poison.
fn commit(
    inner: &DbInner,
    w: &mut Writer,
    c: &Compaction,
    new_files: Vec<(usize, crate::version::FileMeta)>,
    added: &[Arc<crate::version::set::TableFile>],
) -> Result<()> {
    let edit = VersionEdit {
        next_file_number: w.versions.state().next_file_number,
        deleted_files: c.inputs[0]
            .iter()
            .map(|t| (c.level, t.meta.number))
            .chain(c.inputs[1].iter().map(|t| (c.level + 1, t.meta.number)))
            .collect(),
        new_files,
        ..Default::default()
    };
    let version = w.versions.log_and_apply(edit, added.to_vec())?;
    w.versions.rotate_if_needed(
        inner.fs.as_ref(),
        &inner.dir,
        inner.options.max_manifest_size,
    )?;
    {
        let mut state = inner.state.write();
        *state = Arc::new(ReadState {
            mem: state.mem.clone(),
            imm: state.imm.clone(),
            version,
        });
    }
    let live = w.versions.live_tables();
    delete_obsolete_files(
        inner.fs.as_ref(),
        &inner.dir,
        w.versions.log_number(),
        w.versions.manifest_number(),
        &live,
    )
}
