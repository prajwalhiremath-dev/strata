//! Chapter 05 experiment: what the manifest records, and where a flush
//! commits.
//!
//! ```text
//! cargo run --release --example manifest_demo
//! ```
//!
//! Part 1 opens a database on disk, flushes three times, and prints every
//! edit in the manifest, with how many bytes each flush added. Then it
//! reopens and prints the new manifest, which holds one snapshot edit.
//!
//! Part 2 walks one flush step by step on the simulated filesystem. For
//! every step `n` it kills the process after `n` filesystem calls, pulls
//! the plug, and shows what was on disk, what the next open deleted, and
//! where the flushed data came back from.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use strata::fs::{FileSystem, OsFs, SimFs};
use strata::version::read_manifest;
use strata::{Db, Options};

fn main() -> strata::Result<()> {
    let dir = tempfile::tempdir()?;
    what_the_manifest_records(&dir.path().join("db"))?;
    walk_the_commit_point()?;
    Ok(())
}

fn current_manifest(fs: &dyn FileSystem, dir: &Path) -> strata::Result<String> {
    let bytes = fs.read(&dir.join("CURRENT"))?;
    Ok(String::from_utf8_lossy(&bytes).trim_end().to_string())
}

fn what_the_manifest_records(dir: &Path) -> strata::Result<()> {
    println!("Part 1: three flushes, then a reopen\n");
    let fs = OsFs;
    let db = Db::open(dir, Options::default())?;
    let manifest = current_manifest(&fs, dir)?;
    let mut size = fs.open_random(&dir.join(&manifest))?.size()?;
    for round in 0..3u32 {
        for i in 0..1000u32 {
            db.put(format!("key{round}-{i:04}").as_bytes(), b"value")?;
        }
        db.flush()?;
        let now = fs.open_random(&dir.join(&manifest))?.size()?;
        println!(
            "flush {}: the manifest grew by {} bytes",
            round + 1,
            now - size
        );
        size = now;
    }
    println!("\n{manifest} (CURRENT names it):");
    for (i, edit) in read_manifest(&fs, &dir.join(&manifest))?.iter().enumerate() {
        println!("  edit {i}: {edit}");
    }
    db.close()?;
    drop(db);

    let db = Db::open(dir, Options::default())?;
    let manifest = current_manifest(&fs, dir)?;
    println!("\nafter reopening, CURRENT says {manifest:?}:");
    for (i, edit) in read_manifest(&fs, &dir.join(&manifest))?.iter().enumerate() {
        println!("  edit {i}: {edit}");
    }
    println!("directory: {}", fs.list(dir)?.join(" "));
    drop(db);
    Ok(())
}

const DIR: &str = "/db";
const KEYS: u32 = 20;

fn names(fs: &SimFs) -> BTreeSet<String> {
    fs.list(Path::new(DIR)).unwrap().into_iter().collect()
}

fn walk_the_commit_point() -> strata::Result<()> {
    println!("\nPart 2: kill a flush after n filesystem calls, pull the plug, reopen\n");
    println!(
        "{:>3}  {:<26} {:<28} data came back from",
        "n", "the flush's new table", "the old log"
    );
    let mut committed_before = false;
    for n in 0.. {
        let fs = SimFs::new();
        let db = Db::open_with_fs(DIR, Options::default(), Arc::new(fs.clone()))?;
        for i in 0..KEYS {
            db.put(format!("k{i:02}").as_bytes(), b"v")?;
        }
        // Make the starting point durable, so the only unsynced changes a
        // crash can undo are the flush's own.
        fs.sync_dir(Path::new(DIR))?;
        let before = names(&fs);
        let old_log = before.iter().find(|f| f.ends_with(".log")).unwrap().clone();

        fs.kill_after(n);
        let finished = db.flush().is_ok();
        fs.crash();
        drop(db);

        let after_crash = names(&fs);
        let table = after_crash
            .iter()
            .find(|f| f.ends_with(".sst") && !before.contains(*f))
            .cloned();
        // The flush committed if its edit survived in the manifest.
        let manifest = current_manifest(&fs, Path::new(DIR))?;
        let edits = read_manifest(&fs, &Path::new(DIR).join(&manifest))?;
        let committed = edits.iter().any(|e| !e.new_files.is_empty());

        let db = Db::open_with_fs(DIR, Options::default(), Arc::new(fs.clone()))?;
        for i in 0..KEYS {
            assert!(
                db.get(format!("k{i:02}").as_bytes())?.is_some(),
                "lost a key"
            );
        }
        let now = names(&fs);
        let table_fate = match &table {
            None => "not on disk".to_string(),
            Some(t) if now.contains(t) => format!("{t} live"),
            Some(t) => format!("{t} orphan, deleted"),
        };
        let log_fate = match (after_crash.contains(&old_log), committed) {
            (false, _) => format!("{old_log} gone"),
            (true, false) => format!("{old_log} replayed"),
            (true, true) => format!("{old_log} leftover, deleted"),
        };
        let source = if committed { "the table" } else { "the log" };
        let mark = if committed && !committed_before {
            "   <- commit point"
        } else {
            ""
        };
        println!("{n:>3}  {table_fate:<26} {log_fate:<28} {source}{mark}");
        committed_before = committed;
        if finished {
            break;
        }
    }
    println!(
        "\nEvery key came back at every step. The commit point is the step that\n\
         syncs the manifest edit naming the new table."
    );
    Ok(())
}
