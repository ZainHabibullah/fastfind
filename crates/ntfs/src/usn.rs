//! Safe, bounds-checked parsing of `USN_RECORD_V2` / `USN_RECORD_V3`
//! buffers as returned by `FSCTL_ENUM_USN_DATA` and `FSCTL_READ_USN_JOURNAL`.
//! Pure Rust, no Win32 calls, so it is tested on captured fixture bytes.

use thiserror::Error;

/// `FILE_ATTRIBUTE_*` bits we care about.
pub mod attr {
    pub const HIDDEN: u32 = 0x0002;
    pub const SYSTEM: u32 = 0x0004;
    pub const DIRECTORY: u32 = 0x0010;
    pub const REPARSE_POINT: u32 = 0x0400;
}

/// `USN_REASON_*` bits we care about.
pub mod reason {
    pub const DATA_OVERWRITE: u32 = 0x0000_0001;
    pub const FILE_CREATE: u32 = 0x0000_0100;
    pub const FILE_DELETE: u32 = 0x0000_0200;
    pub const RENAME_OLD_NAME: u32 = 0x0000_1000;
    pub const RENAME_NEW_NAME: u32 = 0x0000_2000;
    pub const HARD_LINK_CHANGE: u32 = 0x0001_0000;
    pub const BASIC_INFO_CHANGE: u32 = 0x0000_8000;
    pub const CLOSE: u32 = 0x8000_0000;
}

/// File id of the NTFS root directory (MFT record 5, sequence 5).
pub const NTFS_ROOT_ID: u64 = 0x0005_0000_0000_0005;

const V2_HEADER: usize = 60;
const V3_HEADER: usize = 76;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("buffer shorter than the 8-byte header ({0} bytes)")]
    ShortBuffer(usize),
    #[error("record at offset {offset}: {what}")]
    BadRecord { offset: usize, what: &'static str },
    #[error("record at offset {offset}: 128-bit file id does not fit in 64 bits")]
    WideFileId { offset: usize },
}

/// One parsed record. The name is borrowed as raw UTF-16LE bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsnRecord<'a> {
    pub major_version: u16,
    pub frn: u64,
    pub parent_frn: u64,
    pub usn: i64,
    pub timestamp: i64,
    pub reason: u32,
    pub attributes: u32,
    name_utf16le: &'a [u8],
    raw: &'a [u8],
}

impl<'a> UsnRecord<'a> {
    /// The record's exact bytes (including padding), as found in the buffer.
    pub fn raw(&self) -> &'a [u8] {
        self.raw
    }

    /// The file name as UTF-16 code units.
    /// The name as UTF-16LE bytes, as stored in the record.
    pub fn name_bytes(&self) -> &'a [u8] {
        self.name_utf16le
    }

    pub fn name_units(&self) -> impl Iterator<Item = u16> + 'a {
        self.name_utf16le
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
    }

    /// The file name, lossily decoded (for logs and tests).
    pub fn name_lossy(&self) -> String {
        char::decode_utf16(self.name_units())
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    }

    pub fn is_dir(&self) -> bool {
        self.attributes & attr::DIRECTORY != 0
    }

    /// Maps Win32 attributes to index entry flags.
    pub fn entry_flags(&self) -> u8 {
        use fastfind_core::flags;
        let a = self.attributes;
        let mut f = 0;
        if a & attr::DIRECTORY != 0 {
            f |= flags::DIR;
        }
        if a & attr::HIDDEN != 0 {
            f |= flags::HIDDEN;
        }
        if a & attr::SYSTEM != 0 {
            f |= flags::SYSTEM;
        }
        if a & attr::REPARSE_POINT != 0 {
            f |= flags::REPARSE;
        }
        f
    }
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// Splits an ioctl output buffer into its leading 8-byte value (the next
/// start FRN for `FSCTL_ENUM_USN_DATA`, the next USN for
/// `FSCTL_READ_USN_JOURNAL`) and an iterator over the records after it.
pub fn split_buffer(buf: &[u8]) -> Result<(u64, Records<'_>), ParseError> {
    if buf.len() < 8 {
        return Err(ParseError::ShortBuffer(buf.len()));
    }
    Ok((
        u64_at(buf, 0),
        Records {
            buf,
            pos: 8,
            skipped: 0,
        },
    ))
}

/// Iterator over the records of one buffer. Records with unsupported major
/// versions (e.g. V4 range records) are skipped and counted. After the first
/// malformed record it yields that error and then stops.
pub struct Records<'a> {
    buf: &'a [u8],
    pos: usize,
    skipped: usize,
}

impl Records<'_> {
    /// Number of records skipped because of an unsupported version.
    pub fn skipped(&self) -> usize {
        self.skipped
    }
}

impl<'a> Iterator for Records<'a> {
    type Item = Result<UsnRecord<'a>, ParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let rest = self.buf.len().checked_sub(self.pos)?;
            if rest == 0 {
                return None;
            }
            let offset = self.pos;
            let fail = |what| Some(Err(ParseError::BadRecord { offset, what }));
            if rest < 8 {
                self.pos = self.buf.len();
                return fail("truncated record header");
            }
            let rec = &self.buf[offset..];
            let len = u32_at(rec, 0) as usize;
            if len < 8 || len > rest {
                self.pos = self.buf.len();
                return fail("RecordLength out of range");
            }
            let rec = &rec[..len];
            self.pos += len;
            let major = u16_at(rec, 4);
            let parsed = match major {
                2 => parse_v2(rec, offset),
                3 => parse_v3(rec, offset),
                _ => {
                    self.skipped += 1;
                    continue;
                }
            };
            if parsed.is_err() {
                self.pos = self.buf.len();
            }
            return Some(parsed);
        }
    }
}

fn name_slice(
    rec: &[u8],
    offset: usize,
    header: usize,
    len_at: usize,
) -> Result<&[u8], ParseError> {
    let bad = |what| ParseError::BadRecord { offset, what };
    let name_len = u16_at(rec, len_at) as usize;
    let name_off = u16_at(rec, len_at + 2) as usize;
    if !name_len.is_multiple_of(2) {
        return Err(bad("odd FileNameLength"));
    }
    if name_off < header || name_off + name_len > rec.len() {
        return Err(bad("file name outside record"));
    }
    Ok(&rec[name_off..name_off + name_len])
}

fn parse_v2(rec: &[u8], offset: usize) -> Result<UsnRecord<'_>, ParseError> {
    if rec.len() < V2_HEADER {
        return Err(ParseError::BadRecord {
            offset,
            what: "V2 record shorter than its header",
        });
    }
    Ok(UsnRecord {
        major_version: 2,
        frn: u64_at(rec, 8),
        parent_frn: u64_at(rec, 16),
        usn: u64_at(rec, 24) as i64,
        timestamp: u64_at(rec, 32) as i64,
        reason: u32_at(rec, 40),
        attributes: u32_at(rec, 52),
        name_utf16le: name_slice(rec, offset, V2_HEADER, 56)?,
        raw: rec,
    })
}

/// Narrows a little-endian `FILE_ID_128` to 64 bits (always possible on NTFS).
fn file_id_128(rec: &[u8], at: usize, offset: usize) -> Result<u64, ParseError> {
    if u64_at(rec, at + 8) != 0 {
        return Err(ParseError::WideFileId { offset });
    }
    Ok(u64_at(rec, at))
}

fn parse_v3(rec: &[u8], offset: usize) -> Result<UsnRecord<'_>, ParseError> {
    if rec.len() < V3_HEADER {
        return Err(ParseError::BadRecord {
            offset,
            what: "V3 record shorter than its header",
        });
    }
    Ok(UsnRecord {
        major_version: 3,
        frn: file_id_128(rec, 8, offset)?,
        parent_frn: file_id_128(rec, 24, offset)?,
        usn: u64_at(rec, 40) as i64,
        timestamp: u64_at(rec, 48) as i64,
        reason: u32_at(rec, 56),
        attributes: u32_at(rec, 68),
        name_utf16le: name_slice(rec, offset, V3_HEADER, 72)?,
        raw: rec,
    })
}

/// MFT record number of the `$Extend` metadata directory.
/// Converts a journal record to an index change (SPEC.md §5, §19):
/// `FILE_DELETE` deletes, a lone `RENAME_OLD_NAME` names the entry the
/// following `RENAME_NEW_NAME` replaces, a hard-link change adds or removes
/// one name, and every other record is an upsert of the state it carries,
/// which is a no-op when nothing changed.
///
/// A hard-link record does not say whether the link was added or removed.
/// `link_exists` answers that from the volume (`Some(true)` / `Some(false)`);
/// with `None` the index decides from what it holds.
pub fn record_to_change_with(
    r: &UsnRecord<'_>,
    out: &mut fastfind_core::ChangeBatch,
    link_exists: impl FnOnce(&UsnRecord<'_>) -> Option<bool>,
) {
    let has = |bit: u32| r.reason & bit != 0;
    if has(reason::FILE_DELETE) {
        out.push_delete(r.frn);
    } else if has(reason::RENAME_OLD_NAME) && !has(reason::RENAME_NEW_NAME) {
        out.push_rename_from(r.frn, r.parent_frn, r.name_units());
    } else if has(reason::HARD_LINK_CHANGE) && !has(reason::RENAME_NEW_NAME) && !r.is_dir() {
        // The same change is reported again when the handle closes; acting
        // once keeps the add-or-remove decision from being taken twice.
        if !has(reason::CLOSE) {
            return;
        }
        match link_exists(r) {
            Some(true) => out.push_link(r.frn, r.parent_frn, r.name_units(), r.entry_flags()),
            Some(false) => out.push_unlink(r.frn, r.parent_frn, r.name_units()),
            None => out.push_link_change(r.frn, r.parent_frn, r.name_units(), r.entry_flags()),
        }
    } else {
        out.push_upsert(r.frn, r.parent_frn, r.name_units(), r.entry_flags());
    }
}

/// [`record_to_change_with`] without access to the volume.
pub fn record_to_change(r: &UsnRecord<'_>, out: &mut fastfind_core::ChangeBatch) {
    record_to_change_with(r, out, |_| None);
}

const EXTEND_RECORD: u64 = 11;

/// `FSCTL_ENUM_USN_DATA` does not return `\$Extend` (MFT record 11), so its
/// children (`$RmMetadata`, `$ObjId`, ...) would be orphans. This re-adds
/// `$Extend` under the root, with the exact id its children reference.
#[derive(Debug, Default)]
pub struct ExtendFixup {
    referenced: Option<u64>,
    seen: bool,
}

impl ExtendFixup {
    pub fn observe(&mut self, r: &UsnRecord<'_>) {
        if r.frn & fastfind_core::index::RECORD_MASK == EXTEND_RECORD {
            self.seen = true;
        } else if r.parent_frn & fastfind_core::index::RECORD_MASK == EXTEND_RECORD {
            self.referenced = Some(r.parent_frn);
        }
    }

    pub fn finish(
        self,
        builder: &mut fastfind_core::IndexBuilder,
    ) -> Result<(), fastfind_core::CoreError> {
        use fastfind_core::flags;
        match self.referenced {
            Some(id) if !self.seen => builder.push(
                id,
                NTFS_ROOT_ID,
                "$Extend".encode_utf16(),
                flags::DIR | flags::HIDDEN | flags::SYSTEM,
            ),
            _ => Ok(()),
        }
    }
}

/// Test helpers that encode records exactly as documented for
/// `USN_RECORD_V2` / `USN_RECORD_V3`. Used for edge cases that real
/// captures cannot easily produce.
#[cfg(test)]
pub(crate) mod encode {
    pub struct Rec<'a> {
        pub frn: u64,
        pub parent: u64,
        pub usn: i64,
        pub reason: u32,
        pub attrs: u32,
        pub name: &'a [u16],
    }

    fn pad8(v: &mut Vec<u8>) {
        while !v.len().is_multiple_of(8) {
            v.push(0);
        }
    }

    pub fn v2(r: &Rec) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&0u32.to_le_bytes()); // length, patched below
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&r.frn.to_le_bytes());
        v.extend_from_slice(&r.parent.to_le_bytes());
        v.extend_from_slice(&r.usn.to_le_bytes());
        v.extend_from_slice(&0i64.to_le_bytes()); // timestamp
        v.extend_from_slice(&r.reason.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes()); // source info
        v.extend_from_slice(&0u32.to_le_bytes()); // security id
        v.extend_from_slice(&r.attrs.to_le_bytes());
        v.extend_from_slice(&((r.name.len() * 2) as u16).to_le_bytes());
        v.extend_from_slice(&60u16.to_le_bytes());
        for u in r.name {
            v.extend_from_slice(&u.to_le_bytes());
        }
        pad8(&mut v);
        let len = v.len() as u32;
        v[0..4].copy_from_slice(&len.to_le_bytes());
        v
    }

    pub fn v3(r: &Rec, frn_hi: u64) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&3u16.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&r.frn.to_le_bytes());
        v.extend_from_slice(&frn_hi.to_le_bytes());
        v.extend_from_slice(&r.parent.to_le_bytes());
        v.extend_from_slice(&0u64.to_le_bytes());
        v.extend_from_slice(&r.usn.to_le_bytes());
        v.extend_from_slice(&0i64.to_le_bytes());
        v.extend_from_slice(&r.reason.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&r.attrs.to_le_bytes());
        v.extend_from_slice(&((r.name.len() * 2) as u16).to_le_bytes());
        v.extend_from_slice(&76u16.to_le_bytes());
        for u in r.name {
            v.extend_from_slice(&u.to_le_bytes());
        }
        pad8(&mut v);
        let len = v.len() as u32;
        v[0..4].copy_from_slice(&len.to_le_bytes());
        v
    }

    pub fn buffer(lead: u64, recs: &[Vec<u8>]) -> Vec<u8> {
        let mut b = lead.to_le_bytes().to_vec();
        for r in recs {
            b.extend_from_slice(r);
        }
        b
    }
}

#[cfg(test)]
mod tests {
    use super::encode::*;
    use super::*;

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn rec<'a>(frn: u64, name: &'a [u16]) -> Rec<'a> {
        Rec {
            frn,
            parent: 0x0005_0000_0000_0005,
            usn: 42,
            reason: reason::FILE_CREATE,
            attrs: attr::DIRECTORY | attr::HIDDEN,
            name,
        }
    }

    #[test]
    fn parses_v2_and_v3() {
        let a = u("hello.txt");
        let b = u("文件");
        let buf = buffer(
            0x1234,
            &[
                v2(&rec(0x0001_0000_0000_0010, &a)),
                v3(&rec(0x0002_0000_0000_0011, &b), 0),
            ],
        );
        let (lead, it) = split_buffer(&buf).unwrap();
        assert_eq!(lead, 0x1234);
        let recs: Vec<_> = it.collect::<Result<_, _>>().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].major_version, 2);
        assert_eq!(recs[0].frn, 0x0001_0000_0000_0010);
        assert_eq!(recs[0].parent_frn, 0x0005_0000_0000_0005);
        assert_eq!(recs[0].usn, 42);
        assert_eq!(recs[0].name_lossy(), "hello.txt");
        assert!(recs[0].is_dir());
        assert_eq!(recs[1].major_version, 3);
        assert_eq!(recs[1].name_lossy(), "文件");
        assert_eq!(recs[1].frn, 0x0002_0000_0000_0011);
    }

    #[test]
    fn empty_buffer_after_header_yields_nothing() {
        let buf = 7u64.to_le_bytes();
        let (lead, mut it) = split_buffer(&buf).unwrap();
        assert_eq!(lead, 7);
        assert!(it.next().is_none());
    }

    #[test]
    fn short_buffer_is_error() {
        assert_eq!(
            split_buffer(&[1, 2, 3]).err(),
            Some(ParseError::ShortBuffer(3))
        );
    }

    #[test]
    fn zero_record_length_is_error_not_infinite_loop() {
        let mut buf = 0u64.to_le_bytes().to_vec();
        buf.extend_from_slice(&[0u8; 64]);
        let (_, mut it) = split_buffer(&buf).unwrap();
        assert!(matches!(
            it.next(),
            Some(Err(ParseError::BadRecord { offset: 8, .. }))
        ));
        assert!(it.next().is_none());
    }

    #[test]
    fn record_length_past_end_is_error() {
        let n = u("x");
        let mut r = v2(&rec(1, &n));
        r[0..4].copy_from_slice(&1000u32.to_le_bytes());
        let buf = buffer(0, &[r]);
        let (_, mut it) = split_buffer(&buf).unwrap();
        assert!(matches!(it.next(), Some(Err(_))));
        assert!(it.next().is_none());
    }

    #[test]
    fn name_outside_record_is_error() {
        let n = u("abc");
        let mut r = v2(&rec(1, &n));
        r[56..58].copy_from_slice(&200u16.to_le_bytes()); // FileNameLength too big
        let buf = buffer(0, &[r]);
        let (_, mut it) = split_buffer(&buf).unwrap();
        assert!(matches!(
            it.next(),
            Some(Err(ParseError::BadRecord {
                what: "file name outside record",
                ..
            }))
        ));
    }

    #[test]
    fn truncated_tail_is_error_after_good_records() {
        let n = u("good");
        let mut buf = buffer(0, &[v2(&rec(1, &n))]);
        buf.extend_from_slice(&[1, 2, 3]);
        let (_, it) = split_buffer(&buf).unwrap();
        let v: Vec<_> = it.collect();
        assert_eq!(v.len(), 2);
        assert!(v[0].is_ok());
        assert!(v[1].is_err());
    }

    #[test]
    fn unknown_versions_are_skipped() {
        let n = u("a");
        let mut v4 = v2(&rec(1, &n));
        v4[4..6].copy_from_slice(&4u16.to_le_bytes());
        let ok = v2(&rec(2, &n));
        let buf = buffer(0, &[v4, ok]);
        let (_, mut it) = split_buffer(&buf).unwrap();
        let r = it.next().unwrap().unwrap();
        assert_eq!(r.frn, 2);
        assert!(it.next().is_none());
        assert_eq!(it.skipped(), 1);
    }

    #[test]
    fn wide_v3_id_is_error() {
        let n = u("a");
        let buf = buffer(0, &[v3(&rec(1, &n), 1)]);
        let (_, mut it) = split_buffer(&buf).unwrap();
        assert!(matches!(
            it.next(),
            Some(Err(ParseError::WideFileId { .. }))
        ));
    }

    #[test]
    fn extend_fixup_reattaches_metafile_children() {
        use fastfind_core::{IndexBuilder, ScanMethod, VolumeMeta};
        let extend_id = 0x000B_0000_0000_000B;
        let rm = u("$RmMetadata");
        let child = Rec {
            frn: 0x0001_0000_0000_0030,
            parent: extend_id,
            usn: 1,
            reason: 0,
            attrs: attr::DIRECTORY,
            name: &rm,
        };
        let buf = buffer(0, &[v2(&child)]);
        let (_, recs) = split_buffer(&buf).unwrap();
        let mut b = IndexBuilder::new(NTFS_ROOT_ID);
        let mut fix = ExtendFixup::default();
        for r in recs {
            let r = r.unwrap();
            fix.observe(&r);
            b.push(r.frn, r.parent_frn, r.name_units(), r.entry_flags())
                .unwrap();
        }
        fix.finish(&mut b).unwrap();
        let meta = VolumeMeta {
            drive: 'C',
            volume_serial: 0,
            fs_name: "NTFS".into(),
            method: ScanMethod::Mft,
            journal_id: None,
            next_usn: None,
            indexed_at_unix: 0,
        };
        let (ix, stats) = b.finish(meta).unwrap();
        assert_eq!(stats.orphans, 0);
        assert_eq!(ix.path(1), "C:\\$Extend\\$RmMetadata");
    }

    #[test]
    fn unpaired_surrogate_name_survives() {
        let n = [0x61u16, 0xD800];
        let buf = buffer(0, &[v2(&rec(1, &n))]);
        let (_, mut it) = split_buffer(&buf).unwrap();
        let r = it.next().unwrap().unwrap();
        assert_eq!(r.name_units().collect::<Vec<_>>(), n);
    }
}
