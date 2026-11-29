//! File names in a database directory.
//!
//! Logs, tables and manifests share one number space, so a number
//! identifies a file regardless of its kind:
//!
//! ```text
//! 000007.log        a write-ahead log
//! 000008.sst        a table (live only if the manifest lists it)
//! MANIFEST-000009   a manifest: the log of version edits
//! CURRENT           "MANIFEST-000009\n": which manifest is live
//! CURRENT.tmp       CURRENT being replaced
//! LOCK              held while the database is open
//! ```

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    Log,
    Table,
    Manifest,
}

/// Largest file number strata accepts. A flush a microsecond for a century
/// uses about 2^42 numbers, so anything larger wasn't written by strata,
/// and the cap leaves room for `+ 1` everywhere without overflow checks.
pub(crate) const MAX_FILE_NUMBER: u64 = 1 << 48;

pub(crate) const CURRENT: &str = "CURRENT";
pub(crate) const CURRENT_TMP: &str = "CURRENT.tmp";
const MANIFEST_PREFIX: &str = "MANIFEST-";

/// Parse a file name strata created. Anything else (including `LOCK`) is
/// `None` and left alone.
pub(crate) fn parse_file_name(name: &str) -> Option<(u64, FileKind)> {
    if let Some(stem) = name.strip_prefix(MANIFEST_PREFIX) {
        return Some((parse_number(stem)?, FileKind::Manifest));
    }
    const KINDS: [(&str, FileKind); 2] = [(".sst", FileKind::Table), (".log", FileKind::Log)];
    let (stem, kind) = KINDS
        .iter()
        .find_map(|&(suffix, kind)| Some((name.strip_suffix(suffix)?, kind)))?;
    Some((parse_number(stem)?, kind))
}

fn parse_number(stem: &str) -> Option<u64> {
    // `u64::from_str` accepts a leading '+'; we only ever write digits.
    if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

pub(crate) fn manifest_name(n: u64) -> String {
    format!("{MANIFEST_PREFIX}{n:06}")
}

pub(crate) fn log_name(n: u64) -> String {
    format!("{n:06}.log")
}

pub(crate) fn table_name(n: u64) -> String {
    format!("{n:06}.sst")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        assert_eq!(parse_file_name(&log_name(7)), Some((7, FileKind::Log)));
        assert_eq!(parse_file_name(&table_name(8)), Some((8, FileKind::Table)));
        assert_eq!(
            parse_file_name(&manifest_name(5)),
            Some((5, FileKind::Manifest))
        );
        assert_eq!(manifest_name(5), "MANIFEST-000005");
        assert_eq!(log_name(7), "000007.log");
        assert_eq!(table_name(1_234_567), "1234567.sst");
    }

    #[test]
    fn foreign_names_are_ignored() {
        for name in [
            "LOCK",
            ".log",
            "+1.log",
            "a1.sst",
            "1.sst.bak",
            "1.tmp",
            "",
            "000001.sst.tmp", // milestone 4's temporary name: not ours any more
            "99999999999999999999999.log",
            "MANIFEST-",
            "MANIFEST-+1",
            "MANIFEST-12x",
            "CURRENT",
            "CURRENT.tmp",
        ] {
            assert_eq!(parse_file_name(name), None, "{name:?}");
        }
    }
}
