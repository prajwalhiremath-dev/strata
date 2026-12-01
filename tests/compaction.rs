//! Compaction through the public API.

use std::path::Path;
use std::sync::Arc;

use strata::fs::SimFs;
use strata::{CompactionOptions, Db, Error, Options};

fn open_with(fs: &SimFs, o: Options) -> strata::Result<Db> {
    Db::open_with_fs(Path::new("/db"), o, Arc::new(fs.clone()))
}

#[test]
fn options_validated_at_open() {
    let bad: Vec<(&str, Options)> = vec![
        (
            "l0_trigger",
            Options {
                compaction: CompactionOptions {
                    l0_trigger: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        (
            "level1_size",
            Options {
                compaction: CompactionOptions {
                    level1_size: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        (
            "level_multiplier",
            Options {
                compaction: CompactionOptions {
                    level_multiplier: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        (
            "table_target_size",
            Options {
                compaction: CompactionOptions {
                    table_target_size: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
        ),
        (
            "max_manifest_size",
            Options {
                max_manifest_size: 0,
                ..Default::default()
            },
        ),
    ];
    for (what, o) in bad {
        let fs = SimFs::new();
        let err = open_with(&fs, o)
            .err()
            .unwrap_or_else(|| panic!("{what} accepted"));
        assert!(
            matches!(&err, Error::InvalidArgument(m) if m.contains(what)),
            "{what}: {err:?}"
        );
    }
    open_with(&SimFs::new(), Options::default()).unwrap();
}
