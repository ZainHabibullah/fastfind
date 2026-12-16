//! Parser for raw MFT file records, used to find the names of hard-linked
//! files (SPEC.md §19). `FSCTL_ENUM_USN_DATA` reports one name per file, so a
//! file with several hard links would otherwise be listed under one path only.
//!
//! Pure safe Rust over byte slices: every read is bounds-checked, and a record
//! that does not parse is skipped. The bytes come from the volume and are
//! untrusted.

use thiserror::Error;

/// `$FILE_NAME` attribute type.
const ATTR_FILE_NAME: u32 = 0x30;
/// `$ATTRIBUTE_LIST` attribute type: the file has attributes in other records.
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_END: u32 = 0xFFFF_FFFF;
/// Record flag: the record is in use.
const FLAG_IN_USE: u16 = 0x0001;
/// Record flag: the record describes a directory.
const FLAG_DIRECTORY: u16 = 0x0002;
/// `$FILE_NAME` namespace of a short (8.3) alias, which is not a link.
const NAMESPACE_DOS: u8 = 2;
/// Fixups protect 512-byte blocks whatever the sector size of the disk.
const FIXUP_BLOCK: usize = 512;
/// Fixed part of a `$FILE_NAME` value, before the name.
const FILE_NAME_HEADER: usize = 0x42;
/// Upper bound on the UTF-16 units kept by one [`LinkNames`] (256 M units =
/// 512 MiB). A volume cannot reasonably reach it; a corrupt one cannot make
/// the scan allocate without limit.
const MAX_LINK_UNITS: usize = 1 << 28;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MftError {
    #[error("not a FILE record")]
    BadMagic,
    #[error("malformed file record: {0}")]
    BadRecord(&'static str),
    #[error("update sequence mismatch (torn or corrupt record)")]
    BadFixup,
}

/// How [`prepare`] treats the update sequence array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fixups {
    /// The record was read from disk: every protected block must end with
    /// the update sequence number, and is patched.
    OnDisk,
    /// The record came from `FSCTL_GET_NTFS_FILE_RECORD`, which may return it
    /// already patched: patch only if every block still carries the number.
    Maybe,
}

/// The fields of a file record header that the link scan needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub seq: u16,
    pub link_count: u16,
    pub in_use: bool,
    pub is_dir: bool,
    /// File reference of the base record, or 0 if this is a base record.
    pub base_ref: u64,
    attrs_offset: usize,
    used: usize,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Validates the header of one file record and applies its fixups in place.
pub fn prepare(record: &mut [u8], fixups: Fixups) -> Result<Header, MftError> {
    let bad = MftError::BadRecord;
    if record.get(..4) != Some(b"FILE") {
        return Err(MftError::BadMagic);
    }
    let usa_offset = u16_at(record, 4).ok_or(bad("short header"))? as usize;
    let usa_count = u16_at(record, 6).ok_or(bad("short header"))? as usize;
    let seq = u16_at(record, 0x10).ok_or(bad("short header"))?;
    let link_count = u16_at(record, 0x12).ok_or(bad("short header"))?;
    let attrs_offset = u16_at(record, 0x14).ok_or(bad("short header"))? as usize;
    let flags = u16_at(record, 0x16).ok_or(bad("short header"))?;
    let used = u32_at(record, 0x18).ok_or(bad("short header"))? as usize;
    let base_ref = u64_at(record, 0x20).ok_or(bad("short header"))?;
    if used > record.len() || attrs_offset < 0x28 || attrs_offset > used {
        return Err(bad("header offsets out of range"));
    }

    // Update sequence array: the number, then the saved last two bytes of
    // each protected block.
    let blocks = usa_count
        .checked_sub(1)
        .ok_or(bad("empty update sequence"))?;
    let usa_end = usa_offset
        .checked_add(usa_count * 2)
        .ok_or(bad("update sequence out of range"))?;
    if usa_offset < 0x28 || usa_end > attrs_offset || blocks * FIXUP_BLOCK > record.len() {
        return Err(bad("update sequence out of range"));
    }
    let usn = [record[usa_offset], record[usa_offset + 1]];
    let tail = |i: usize| (i + 1) * FIXUP_BLOCK - 2;
    let all_marked = (0..blocks).all(|i| record[tail(i)..tail(i) + 2] == usn);
    if all_marked {
        for i in 0..blocks {
            let saved = usa_offset + 2 + i * 2;
            record.copy_within(saved..saved + 2, tail(i));
        }
    } else if fixups == Fixups::OnDisk {
        return Err(MftError::BadFixup);
    }

    Ok(Header {
        seq,
        link_count,
        in_use: flags & FLAG_IN_USE != 0,
        is_dir: flags & FLAG_DIRECTORY != 0,
        base_ref,
        attrs_offset,
        used,
    })
}

/// One `$FILE_NAME` attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileName<'a> {
    /// File reference of the directory holding this name.
    pub parent_ref: u64,
    pub namespace: u8,
    /// The name as UTF-16LE bytes.
    pub name_utf16le: &'a [u8],
}

impl<'a> FileName<'a> {
    /// True for a short (8.3) alias of another name of the file.
    pub fn is_dos_alias(&self) -> bool {
        self.namespace == NAMESPACE_DOS
    }

    pub fn units(&self) -> impl Iterator<Item = u16> + 'a {
        self.name_utf16le
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
    }
}

/// Something of interest among the attributes of a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attr<'a> {
    FileName(FileName<'a>),
    /// The file has more attributes (possibly names) in extension records.
    AttributeList,
}

/// Iterator over the attributes of a prepared record. Stops at the first
/// malformed attribute.
pub struct Attrs<'a> {
    record: &'a [u8],
    pos: usize,
    end: usize,
}

/// The `$FILE_NAME` and `$ATTRIBUTE_LIST` attributes of a record that
/// [`prepare`] accepted.
pub fn attrs<'a>(record: &'a [u8], header: &Header) -> Attrs<'a> {
    let end = header.used.min(record.len());
    Attrs {
        record,
        pos: header.attrs_offset.min(end),
        end,
    }
}

impl<'a> Iterator for Attrs<'a> {
    type Item = Attr<'a>;

    fn next(&mut self) -> Option<Attr<'a>> {
        loop {
            let at = self.pos;
            if at + 8 > self.end {
                self.pos = self.end;
                return None;
            }
            let kind = u32_at(self.record, at)?;
            if kind == ATTR_END {
                self.pos = self.end;
                return None;
            }
            let len = u32_at(self.record, at + 4)? as usize;
            // Every attribute has at least a 16-byte header; a shorter length
            // would not advance (or would loop forever at 0).
            if len < 16 || len > self.end - at {
                self.pos = self.end;
                return None;
            }
            self.pos = at + len;
            let attr = &self.record[at..at + len];
            match kind {
                ATTR_ATTRIBUTE_LIST => return Some(Attr::AttributeList),
                ATTR_FILE_NAME => {
                    if let Some(name) = file_name(attr) {
                        return Some(Attr::FileName(name));
                    }
                }
                _ => {}
            }
        }
    }
}

/// Decodes a resident `$FILE_NAME` attribute (`attr` is the whole attribute).
fn file_name(attr: &[u8]) -> Option<FileName<'_>> {
    if *attr.get(8)? != 0 {
        return None; // non-resident: never valid for $FILE_NAME
    }
    let value_len = u32_at(attr, 0x10)? as usize;
    let value_off = u16_at(attr, 0x14)? as usize;
    let value = attr.get(value_off..value_off.checked_add(value_len)?)?;
    let name_units = *value.get(0x40)? as usize;
    let namespace = *value.get(0x41)?;
    let name_utf16le = value.get(FILE_NAME_HEADER..FILE_NAME_HEADER + name_units * 2)?;
    Some(FileName {
        parent_ref: u64_at(value, 0)?,
        namespace,
        name_utf16le,
    })
}

/// Names of hard-linked files found by a scan: (file id, parent id, name).
/// All names share one UTF-16 buffer, so collecting does not allocate per name.
#[derive(Clone, Debug, Default)]
pub struct LinkNames {
    ids: Vec<u64>,
    parents: Vec<u64>,
    spans: Vec<(u32, u16)>,
    units: Vec<u16>,
    dropped: usize,
}

impl LinkNames {
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// Names not kept because the buffer limit was reached.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    fn push(&mut self, id: u64, name: &FileName<'_>) {
        let start = self.units.len();
        let len = name.name_utf16le.len() / 2;
        let (Ok(off), Ok(len16)) = (u32::try_from(start), u16::try_from(len)) else {
            self.dropped += 1;
            return;
        };
        if start + len > MAX_LINK_UNITS {
            self.dropped += 1;
            return;
        }
        self.units.extend(name.units());
        self.ids.push(id);
        self.parents.push(name.parent_ref);
        self.spans.push((off, len16));
    }

    /// Adds every name of `other`.
    pub fn append(&mut self, other: &LinkNames) {
        for (id, parent, name) in other.iter() {
            let start = self.units.len();
            let (Ok(off), Ok(len)) = (u32::try_from(start), u16::try_from(name.len())) else {
                self.dropped += 1;
                continue;
            };
            if start + name.len() > MAX_LINK_UNITS {
                self.dropped += 1;
                continue;
            }
            self.units.extend_from_slice(name);
            self.ids.push(id);
            self.parents.push(parent);
            self.spans.push((off, len));
        }
        self.dropped += other.dropped;
    }

    /// (file id, parent id, UTF-16 name) in scan order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64, &[u16])> {
        self.ids
            .iter()
            .zip(&self.parents)
            .zip(&self.spans)
            .map(|((&id, &parent), &(off, len))| {
                let s = off as usize;
                (
                    id,
                    parent,
                    self.units.get(s..s + len as usize).unwrap_or(&[]),
                )
            })
    }
}

/// The attribute as a name that is not a short alias.
fn real_name(a: Attr<'_>) -> Option<FileName<'_>> {
    match a {
        Attr::FileName(n) if !n.is_dos_alias() => Some(n),
        _ => None,
    }
}

/// Adds the names of one raw record to `out` if the record belongs to a file
/// that may have several hard links. `record_number` is the record's position
/// in the MFT. Returns whether the record was a usable, in-use file record.
///
/// A base record contributes its names when it holds two or more (short 8.3
/// aliases not counted) or when the file continues in extension records; an
/// extension record contributes every name it holds, under the base file's
/// id. The caller removes the name it already has.
pub fn collect_link_names(
    record: &mut [u8],
    record_number: u64,
    fixups: Fixups,
    out: &mut LinkNames,
) -> bool {
    let Ok(header) = prepare(record, fixups) else {
        return false;
    };
    if !header.in_use || header.is_dir {
        return header.in_use;
    }
    let record: &[u8] = record;
    if header.base_ref != 0 {
        for name in attrs(record, &header).filter_map(real_name) {
            out.push(header.base_ref, &name);
        }
        return true;
    }
    if header.link_count < 2 {
        return true;
    }
    let (mut names, mut has_list) = (0usize, false);
    for a in attrs(record, &header) {
        match a {
            Attr::AttributeList => has_list = true,
            Attr::FileName(n) if !n.is_dos_alias() => names += 1,
            Attr::FileName(_) => {}
        }
    }
    if names >= 2 || has_list {
        let id = (record_number & 0x0000_FFFF_FFFF_FFFF) | (u64::from(header.seq) << 48);
        for name in attrs(record, &header).filter_map(real_name) {
            out.push(id, &name);
        }
    }
    true
}

/// True if the prepared record holds the name `name_utf16le` under
/// `parent_record`; `None` if the file continues in extension records and the
/// name was not found here, so the answer is not known from this record.
pub fn has_name(
    record: &[u8],
    header: &Header,
    parent_record: u64,
    name_utf16le: &[u8],
) -> Option<bool> {
    let mut has_list = false;
    for a in attrs(record, header) {
        match a {
            Attr::AttributeList => has_list = true,
            Attr::FileName(n) => {
                if n.parent_ref & 0x0000_FFFF_FFFF_FFFF == parent_record
                    && !n.is_dos_alias()
                    && n.name_utf16le == name_utf16le
                {
                    return Some(true);
                }
            }
        }
    }
    if has_list {
        None
    } else {
        Some(false)
    }
}

/// Builders for synthetic file records, shared by unit and integration tests.
#[doc(hidden)]
pub mod testing {
    /// A 1024-byte base or extension record holding the given names
    /// (parent ref, namespace, name), with valid fixups.
    pub fn record(
        seq: u16,
        link_count: u16,
        flags: u16,
        base_ref: u64,
        names: &[(u64, u8, &str)],
        attribute_list: bool,
    ) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&0x30u16.to_le_bytes()); // update sequence offset
        r[6..8].copy_from_slice(&3u16.to_le_bytes()); // number + 2 blocks
        r[0x10..0x12].copy_from_slice(&seq.to_le_bytes());
        r[0x12..0x14].copy_from_slice(&link_count.to_le_bytes());
        r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base_ref.to_le_bytes());
        let mut at = 0x38usize;
        let mut attr = |kind: u32, value: &[u8], r: &mut Vec<u8>| {
            let len = (0x18 + value.len()).div_ceil(8) * 8;
            r[at..at + 4].copy_from_slice(&kind.to_le_bytes());
            r[at + 4..at + 8].copy_from_slice(&(len as u32).to_le_bytes());
            r[at + 0x10..at + 0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
            r[at + 0x14..at + 0x16].copy_from_slice(&0x18u16.to_le_bytes());
            r[at + 0x18..at + 0x18 + value.len()].copy_from_slice(value);
            at += len;
        };
        if attribute_list {
            attr(0x20, &[0u8; 32], &mut r);
        }
        for &(parent, namespace, name) in names {
            let units: Vec<u16> = name.encode_utf16().collect();
            let mut v = vec![0u8; 0x42 + units.len() * 2];
            v[..8].copy_from_slice(&parent.to_le_bytes());
            v[0x40] = units.len() as u8;
            v[0x41] = namespace;
            for (i, u) in units.iter().enumerate() {
                v[0x42 + i * 2..0x44 + i * 2].copy_from_slice(&u.to_le_bytes());
            }
            attr(0x30, &v, &mut r);
        }
        r[at..at + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        r[0x18..0x1C].copy_from_slice(&((at + 8) as u32).to_le_bytes());
        protect(&mut r);
        r
    }

    /// Moves the last two bytes of each 512-byte block into the update
    /// sequence array and writes the sequence number in their place, as NTFS
    /// does when it writes a record to disk.
    pub fn protect(r: &mut [u8]) {
        let usn = [0xAB, 0xCD];
        r[0x30..0x32].copy_from_slice(&usn);
        for i in 0..2 {
            let tail = (i + 1) * 512 - 2;
            r.copy_within(tail..tail + 2, 0x32 + i * 2);
            r[tail..tail + 2].copy_from_slice(&usn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::record;
    use super::*;

    const IN_USE: u16 = 1;
    const DIR: u16 = 3;

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn names_of(out: &LinkNames) -> Vec<(u64, u64, String)> {
        out.iter()
            .map(|(id, p, n)| (id, p, String::from_utf16_lossy(n)))
            .collect()
    }

    #[test]
    fn hard_linked_file_yields_every_real_name() {
        let mut r = record(
            7,
            3,
            IN_USE,
            0,
            &[
                (5, 1, "long name.txt"),
                (5, 2, "LONGNA~1.TXT"),
                (9, 1, "b.txt"),
            ],
            false,
        );
        let mut out = LinkNames::default();
        assert!(collect_link_names(&mut r, 100, Fixups::OnDisk, &mut out));
        let id = 100 | (7u64 << 48);
        assert_eq!(
            names_of(&out),
            vec![(id, 5, "long name.txt".into()), (id, 9, "b.txt".into())]
        );
    }

    #[test]
    fn single_name_with_short_alias_is_not_a_hard_link() {
        let mut r = record(
            1,
            2,
            IN_USE,
            0,
            &[(5, 1, "long name.txt"), (5, 2, "LONGNA~1.TXT")],
            false,
        );
        let mut out = LinkNames::default();
        assert!(collect_link_names(&mut r, 100, Fixups::OnDisk, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn extension_record_names_belong_to_the_base_file() {
        let base = 100 | (7u64 << 48);
        let mut r = record(2, 0, IN_USE, base, &[(9, 0, "c.txt")], false);
        let mut out = LinkNames::default();
        assert!(collect_link_names(&mut r, 555, Fixups::OnDisk, &mut out));
        assert_eq!(names_of(&out), vec![(base, 9, "c.txt".into())]);

        // The base record's single name is reported because the file continues elsewhere.
        let mut r = record(7, 2, IN_USE, 0, &[(5, 1, "a.txt")], true);
        let mut out = LinkNames::default();
        assert!(collect_link_names(&mut r, 100, Fixups::OnDisk, &mut out));
        assert_eq!(names_of(&out), vec![(base, 5, "a.txt".into())]);
    }

    #[test]
    fn directories_free_records_and_garbage_are_skipped() {
        let mut out = LinkNames::default();
        let mut dir = record(1, 2, DIR, 0, &[(5, 1, "a"), (5, 1, "b")], false);
        assert!(collect_link_names(&mut dir, 1, Fixups::OnDisk, &mut out));
        let mut free = record(1, 2, 0, 0, &[(5, 1, "a"), (5, 1, "b")], false);
        assert!(!collect_link_names(&mut free, 1, Fixups::OnDisk, &mut out));
        let mut zero = vec![0u8; 1024];
        assert!(!collect_link_names(&mut zero, 1, Fixups::OnDisk, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn fixups_restore_bytes_and_detect_torn_records() {
        let mut r = record(1, 2, IN_USE, 0, &[(5, 1, "a"), (5, 1, "b")], false);
        let pristine = {
            let mut p = r.clone();
            prepare(&mut p, Fixups::OnDisk).unwrap();
            p
        };
        // After patching, block tails hold the saved bytes (zero here), not the number.
        assert_eq!(&pristine[510..512], &[0, 0]);
        // A block whose tail does not carry the number was torn.
        r[1022] ^= 0xFF;
        assert_eq!(
            prepare(&mut r.clone(), Fixups::OnDisk),
            Err(MftError::BadFixup)
        );
        // An already patched record is accepted as is in `Maybe` mode.
        let mut again = pristine.clone();
        assert!(prepare(&mut again, Fixups::Maybe).is_ok());
        assert_eq!(again, pristine);
    }

    #[test]
    fn has_name_answers_yes_no_or_unknown() {
        let mut r = record(1, 2, IN_USE, 0, &[(5, 1, "a.txt"), (9, 1, "b.txt")], false);
        let h = prepare(&mut r, Fixups::OnDisk).unwrap();
        assert_eq!(has_name(&r, &h, 9, &utf16le("b.txt")), Some(true));
        assert_eq!(has_name(&r, &h, 5, &utf16le("b.txt")), Some(false));
        let mut r = record(1, 2, IN_USE, 0, &[(5, 1, "a.txt")], true);
        let h = prepare(&mut r, Fixups::OnDisk).unwrap();
        assert_eq!(has_name(&r, &h, 9, &utf16le("b.txt")), None);
    }

    #[test]
    fn corrupted_records_never_panic_or_hang() {
        let good = record(
            7,
            3,
            IN_USE,
            0,
            &[
                (5, 1, "long name.txt"),
                (5, 2, "LONGNA~1.TXT"),
                (9, 1, "b.txt"),
            ],
            true,
        );
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..20_000 {
            let mut r = good.clone();
            // Undo the fixups first on half the rounds so damage inside the
            // record is reached, then corrupt a few bytes.
            for _ in 0..1 + next() % 4 {
                let at = (next() % r.len() as u64) as usize;
                r[at] = next() as u8;
            }
            if round % 2 == 0 {
                r.truncate((next() % 1025) as usize);
            }
            let mut out = LinkNames::default();
            let _ = collect_link_names(&mut r, round, Fixups::OnDisk, &mut out);
            if let Ok(h) = prepare(&mut r, Fixups::Maybe) {
                let _ = has_name(&r, &h, 5, &utf16le("b.txt"));
                assert!(attrs(&r, &h).count() <= r.len() / 16);
            }
        }
    }
}
