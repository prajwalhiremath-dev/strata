//! [`VersionEdit`]: one change to the set of live files, and its encoding.
//!
//! ```text
//! edit = (tag varint32, fields)*
//!   1  log_number        varint64      logs numbered below this are in tables
//!   2  next_file_number  varint64
//!   3  last_sequence     varint64
//!   4  new file          level varint32, number varint64, file_size varint64,
//!                        smallest (varint32 len + bytes), largest (same)
//!   5  deleted file      level varint32, number varint64
//! ```
//!
//! Every field carries its own tag, so a later milestone can add a field
//! without changing the meaning of the existing ones (the lesson of
//! chapter 03's footer, which had to become version 2).

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;

use crate::coding::{get_varint32, get_varint64, put_varint32, put_varint64};
use crate::key::{SeqNo, compare_encoded};
use crate::{Error, Result};

/// Number of levels in a version. Only L0 is used until compaction (M7).
pub const NUM_LEVELS: usize = 7;

const TAG_LOG_NUMBER: u32 = 1;
const TAG_NEXT_FILE: u32 = 2;
const TAG_LAST_SEQUENCE: u32 = 3;
const TAG_NEW_FILE: u32 = 4;
const TAG_DELETED_FILE: u32 = 5;

/// What the manifest records about one table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMeta {
    pub number: u64,
    pub file_size: u64,
    /// Smallest and largest encoded internal key in the table.
    pub smallest: Vec<u8>,
    pub largest: Vec<u8>,
}

/// One change to the database's set of files. Fields left `None` (or empty)
/// are unchanged by this edit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionEdit {
    /// Every log numbered below this is fully in tables.
    pub log_number: Option<u64>,
    pub next_file_number: Option<u64>,
    pub last_sequence: Option<SeqNo>,
    /// `(level, number)`.
    pub deleted_files: BTreeSet<(usize, u64)>,
    /// `(level, table)`, in the order added.
    pub new_files: Vec<(usize, FileMeta)>,
}

impl VersionEdit {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (tag, value) in [
            (TAG_LOG_NUMBER, self.log_number),
            (TAG_NEXT_FILE, self.next_file_number),
            (TAG_LAST_SEQUENCE, self.last_sequence),
        ] {
            if let Some(v) = value {
                put_varint32(&mut out, tag);
                put_varint64(&mut out, v);
            }
        }
        for &(level, number) in &self.deleted_files {
            put_varint32(&mut out, TAG_DELETED_FILE);
            put_varint32(&mut out, level as u32);
            put_varint64(&mut out, number);
        }
        for (level, f) in &self.new_files {
            put_varint32(&mut out, TAG_NEW_FILE);
            put_varint32(&mut out, *level as u32);
            put_varint64(&mut out, f.number);
            put_varint64(&mut out, f.file_size);
            for key in [&f.smallest, &f.largest] {
                put_varint32(&mut out, key.len() as u32);
                out.extend_from_slice(key);
            }
        }
        out
    }

    /// Parse an encoded edit. Never panics; anything malformed is
    /// [`Error::Corruption`].
    pub fn decode(src: &[u8]) -> Result<VersionEdit> {
        let mut r = Reader { src, pos: 0 };
        let mut edit = VersionEdit::default();
        while !r.done() {
            match r.u32()? {
                TAG_LOG_NUMBER => set_once(&mut edit.log_number, r.u64()?, "log_number")?,
                TAG_NEXT_FILE => {
                    set_once(&mut edit.next_file_number, r.u64()?, "next_file_number")?
                }
                TAG_LAST_SEQUENCE => set_once(&mut edit.last_sequence, r.u64()?, "last_sequence")?,
                TAG_DELETED_FILE => {
                    let level = r.level()?;
                    let number = r.u64()?;
                    edit.deleted_files.insert((level, number));
                }
                TAG_NEW_FILE => {
                    let level = r.level()?;
                    let number = r.u64()?;
                    let file_size = r.u64()?;
                    let smallest = r.key()?;
                    let largest = r.key()?;
                    if compare_encoded(&smallest, &largest) == Ordering::Greater {
                        return Err(corrupt(&format!("table #{number}: smallest > largest")));
                    }
                    edit.new_files.push((
                        level,
                        FileMeta {
                            number,
                            file_size,
                            smallest,
                            largest,
                        },
                    ));
                }
                tag => return Err(corrupt(&format!("unknown tag {tag}"))),
            }
        }
        Ok(edit)
    }
}

impl fmt::Display for VersionEdit {
    /// One line, e.g. `log 12, next 14, last_seq 5031, -L0 #3, +L0 #13 (40512 B)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if let Some(n) = self.log_number {
            parts.push(format!("log {n}"));
        }
        if let Some(n) = self.next_file_number {
            parts.push(format!("next {n}"));
        }
        if let Some(n) = self.last_sequence {
            parts.push(format!("last_seq {n}"));
        }
        for (level, number) in &self.deleted_files {
            parts.push(format!("-L{level} #{number}"));
        }
        for (level, m) in &self.new_files {
            parts.push(format!("+L{level} #{} ({} B)", m.number, m.file_size));
        }
        if parts.is_empty() {
            return f.write_str("(empty edit)");
        }
        f.write_str(&parts.join(", "))
    }
}

fn corrupt(msg: &str) -> Error {
    Error::Corruption(format!("version edit: {msg}"))
}

fn set_once(slot: &mut Option<u64>, v: u64, name: &str) -> Result<()> {
    if slot.replace(v).is_some() {
        return Err(corrupt(&format!("{name} appears twice")));
    }
    Ok(())
}

struct Reader<'a> {
    src: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn done(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn u32(&mut self) -> Result<u32> {
        let (v, n) = get_varint32(&self.src[self.pos..])?;
        self.pos += n;
        Ok(v)
    }

    fn u64(&mut self) -> Result<u64> {
        let (v, n) = get_varint64(&self.src[self.pos..])?;
        self.pos += n;
        Ok(v)
    }

    fn level(&mut self) -> Result<usize> {
        let level = self.u32()? as usize;
        if level >= NUM_LEVELS {
            return Err(corrupt(&format!("level {level} out of range")));
        }
        Ok(level)
    }

    /// A length-prefixed encoded internal key (at least the 8-byte trailer).
    fn key(&mut self) -> Result<Vec<u8>> {
        let len = self.u32()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.src.len())
            .ok_or_else(|| corrupt("key runs past the end"))?;
        if len < 8 {
            return Err(corrupt(&format!("{len}-byte key is not an internal key")));
        }
        let key = self.src[self.pos..end].to_vec();
        self.pos = end;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::{InternalKey, ValueKind};
    use proptest::prelude::*;

    fn ik(user: &[u8], seq: u64) -> Vec<u8> {
        InternalKey::new(user, seq, ValueKind::Put).encode()
    }

    fn is_corrupt(bytes: &[u8]) -> bool {
        matches!(VersionEdit::decode(bytes), Err(Error::Corruption(_)))
    }

    fn file_meta() -> impl Strategy<Value = FileMeta> {
        (
            any::<u64>(),
            any::<u64>(),
            proptest::collection::vec(any::<u8>(), 0..6),
            proptest::collection::vec(any::<u8>(), 0..6),
            0u64..1000,
            0u64..1000,
        )
            .prop_map(|(number, file_size, a, b, sa, sb)| {
                let (mut x, mut y) = (ik(&a, sa), ik(&b, sb));
                if compare_encoded(&x, &y) == Ordering::Greater {
                    std::mem::swap(&mut x, &mut y);
                }
                FileMeta {
                    number,
                    file_size,
                    smallest: x,
                    largest: y,
                }
            })
    }

    fn edit() -> impl Strategy<Value = VersionEdit> {
        (
            proptest::option::of(any::<u64>()),
            proptest::option::of(any::<u64>()),
            proptest::option::of(any::<u64>()),
            proptest::collection::btree_set((0..NUM_LEVELS, any::<u64>()), 0..4),
            proptest::collection::vec((0..NUM_LEVELS, file_meta()), 0..4),
        )
            .prop_map(
                |(log_number, next_file_number, last_sequence, deleted_files, new_files)| {
                    VersionEdit {
                        log_number,
                        next_file_number,
                        last_sequence,
                        deleted_files,
                        new_files,
                    }
                },
            )
    }

    proptest! {
        #[test]
        fn round_trip(e in edit()) {
            prop_assert_eq!(VersionEdit::decode(&e.encode()).unwrap(), e);
        }

        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            let _ = VersionEdit::decode(&bytes);
        }
    }

    #[test]
    fn exact_bytes() {
        let e = VersionEdit {
            log_number: Some(5),
            next_file_number: Some(9),
            ..Default::default()
        };
        assert_eq!(e.encode(), vec![1, 5, 2, 9]);

        let (k1, k2) = (ik(b"k1", 1), ik(b"k2", 1));
        let e = VersionEdit {
            new_files: vec![(
                0,
                FileMeta {
                    number: 7,
                    file_size: 300,
                    smallest: k1.clone(),
                    largest: k2.clone(),
                },
            )],
            ..Default::default()
        };
        let mut want = vec![4, 0, 7, 0xAC, 0x02, 10];
        want.extend_from_slice(&k1);
        want.push(10);
        want.extend_from_slice(&k2);
        assert_eq!(e.encode(), want);
    }

    #[test]
    fn empty_edit_is_empty_bytes() {
        assert!(VersionEdit::default().encode().is_empty());
        assert_eq!(VersionEdit::decode(&[]).unwrap(), VersionEdit::default());
    }

    #[test]
    fn rejects() {
        let good_file = |level: u8, a: &[u8], b: &[u8]| {
            let mut v = vec![4, level, 7, 1, a.len() as u8];
            v.extend_from_slice(a);
            v.push(b.len() as u8);
            v.extend_from_slice(b);
            v
        };
        let (k1, k2) = (ik(b"k1", 1), ik(b"k2", 1));
        assert!(
            !is_corrupt(&good_file(0, &k1, &k2)),
            "the baseline is valid"
        );
        assert!(is_corrupt(&[6, 1]), "unknown tag");
        assert!(is_corrupt(&[1, 0x80]), "truncated varint");
        let mut cut = good_file(0, &k1, &k2);
        cut.pop();
        assert!(is_corrupt(&cut), "truncated key");
        assert!(is_corrupt(&good_file(7, &k1, &k2)), "level 7");
        assert!(is_corrupt(&good_file(0, &k1[..7], &k2)), "7-byte key");
        assert!(is_corrupt(&good_file(0, &k2, &k1)), "smallest > largest");
        assert!(is_corrupt(&[1, 5, 1, 6]), "tag 1 twice");
        assert!(is_corrupt(&[5, 9, 1]), "deleted file at level 9");
    }

    #[test]
    fn display() {
        let e = VersionEdit {
            log_number: Some(12),
            next_file_number: Some(14),
            last_sequence: Some(5031),
            deleted_files: [(0, 3)].into(),
            new_files: vec![(
                0,
                FileMeta {
                    number: 13,
                    file_size: 40512,
                    smallest: ik(b"a", 1),
                    largest: ik(b"b", 1),
                },
            )],
        };
        assert_eq!(
            e.to_string(),
            "log 12, next 14, last_seq 5031, -L0 #3, +L0 #13 (40512 B)"
        );
        assert_eq!(VersionEdit::default().to_string(), "(empty edit)");
    }
}
