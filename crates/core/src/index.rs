//! The per-volume name index. See SPEC.md §4.

use bytemuck::{Pod, Zeroable};
use serde::{Deserialize, Serialize};

/// Sentinel for "no entry" in `parent` and `rec_to_idx`.
pub const NONE: u32 = u32::MAX;
/// The volume root is always entry 0.
pub const ROOT: u32 = 0;
/// Mask for the record-number part of a file id (low 48 bits on NTFS).
pub const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// Maximum depth followed when rebuilding a path (cycle guard).
pub const MAX_DEPTH: usize = 512;

/// Entry flag bits.
pub mod flags {
    pub const DIR: u8 = 1 << 0;
    pub const HIDDEN: u8 = 1 << 1;
    pub const SYSTEM: u8 = 1 << 2;
    pub const REPARSE: u8 = 1 << 3;
    /// Parent chain does not reach the volume root.
    pub const ORPHAN: u8 = 1 << 4;
    /// Name contains an unpaired surrogate (displayed with U+FFFD).
    pub const LOSSY_NAME: u8 = 1 << 5;
}

/// Splits a 64-bit file id into (record number, sequence number).
#[inline]
pub fn split_id(id: u64) -> (u64, u16) {
    (id & RECORD_MASK, (id >> 48) as u16)
}

/// One file or directory. 12 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct Entry {
    /// Offset of the name in `names` and `folded`.
    pub name_off: u32,
    /// Index of the parent entry, or [`NONE`].
    pub parent: u32,
    /// Name length in bytes.
    pub name_len: u16,
    /// See [`flags`].
    pub flags: u8,
    pub _pad: u8,
}

impl Entry {
    #[inline]
    pub fn is_dir(&self) -> bool {
        self.flags & flags::DIR != 0
    }
}

/// An additional name of a file that has several hard links: entry `idx` is
/// another name of MFT record `rec`, whose first name is the entry the record
/// map points to. 16 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct Link {
    pub rec: u64,
    pub idx: u32,
    pub _pad: u32,
}

/// How a volume was indexed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScanMethod {
    /// `FSCTL_ENUM_USN_DATA` (fast path).
    Mft,
    /// Directory walk (fallback).
    Walk,
}

/// Volume-level metadata stored with the index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMeta {
    /// Drive letter, upper case (e.g. 'C').
    pub drive: char,
    pub volume_serial: u32,
    pub fs_name: String,
    pub method: ScanMethod,
    pub journal_id: Option<u64>,
    pub next_usn: Option<i64>,
    /// Seconds since the Unix epoch when the scan finished.
    pub indexed_at_unix: u64,
}

/// The name index of one volume.
#[derive(Clone, Debug)]
pub struct VolumeIndex {
    pub(crate) entries: Vec<Entry>,
    pub(crate) names: Vec<u8>,
    pub(crate) folded: Vec<u8>,
    pub(crate) seq: Vec<u16>,
    pub(crate) rec_to_idx: Vec<u32>,
    pub(crate) name_rank: Vec<u32>,
    /// Additional names of hard-linked files, sorted by (record, entry).
    pub(crate) links: Vec<Link>,
    pub(crate) meta: VolumeMeta,
    /// Lazily built folder paths (see [`crate::paths`]).
    pub(crate) dir_paths: std::sync::OnceLock<crate::paths::DirPaths>,
    /// Lazily built inverse of `name_rank`: entry indices in name order.
    pub(crate) name_order: std::sync::OnceLock<Vec<u32>>,
}

/// Heap usage of each part of an index, in bytes.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct MemoryBreakdown {
    pub entries: usize,
    pub names: usize,
    pub folded: usize,
    pub seq: usize,
    pub rec_to_idx: usize,
    pub name_rank: usize,
    pub links: usize,
}

impl MemoryBreakdown {
    pub fn total(&self) -> usize {
        self.entries
            + self.names
            + self.folded
            + self.seq
            + self.rec_to_idx
            + self.name_rank
            + self.links
    }
}

impl VolumeIndex {
    /// Folded folder paths, built on first call (tens of ms on large volumes).
    pub fn dir_paths(&self) -> &crate::paths::DirPaths {
        self.dir_paths
            .get_or_init(|| crate::paths::DirPaths::build(self))
    }

    /// Entry indices in name order (the inverse of `name_rank`), built on
    /// first call in O(n).
    pub fn name_order(&self) -> &[u32] {
        self.name_order.get_or_init(|| {
            let mut order = vec![0u32; self.name_rank.len()];
            for (i, &r) in self.name_rank.iter().enumerate() {
                if let Some(slot) = order.get_mut(r as usize) {
                    *slot = i as u32;
                }
            }
            order
        })
    }

    pub fn meta(&self) -> &VolumeMeta {
        &self.meta
    }

    /// Sequence number of entry `idx`.
    #[inline]
    pub fn seq(&self, idx: u32) -> u16 {
        self.seq[idx as usize]
    }

    /// Every (file id, entry index) pair, in record order.
    pub fn file_ids(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.rec_to_idx
            .iter()
            .enumerate()
            .filter(|(_, &i)| i != NONE)
            .map(|(rec, &i)| (rec as u64 | (u64::from(self.seq[i as usize]) << 48), i))
    }

    /// Entry index of MFT record `rec` (sequence not checked).
    #[inline]
    pub(crate) fn rec_slot(&self, rec: u64) -> Option<u32> {
        let i = *self.rec_to_idx.get(usize::try_from(rec).ok()?)?;
        (i != NONE).then_some(i)
    }

    /// The additional names (hard links) of MFT record `rec`, if any.
    #[inline]
    pub(crate) fn extra_links(&self, rec: u64) -> &[Link] {
        let start = self.links.partition_point(|l| l.rec < rec);
        let len = self.links[start..].partition_point(|l| l.rec == rec);
        &self.links[start..start + len]
    }

    /// Number of additional hard-link names in the index.
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    /// Number of entries, including the root.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub(crate) fn folded_arena(&self) -> &[u8] {
        &self.folded
    }

    /// Entry at `idx`. Panics if out of range (indices come from this index).
    #[inline]
    pub fn entry(&self, idx: u32) -> &Entry {
        &self.entries[idx as usize]
    }

    /// Raw WTF-8 name bytes of `idx`.
    #[inline]
    pub fn name(&self, idx: u32) -> &[u8] {
        let e = self.entry(idx);
        let start = e.name_off as usize;
        &self.names[start..start + e.name_len as usize]
    }

    /// Case-folded name bytes of `idx`.
    #[inline]
    pub fn folded_name(&self, idx: u32) -> &[u8] {
        let e = self.entry(idx);
        let start = e.name_off as usize;
        &self.folded[start..start + e.name_len as usize]
    }

    /// Position of `idx` in name order.
    #[inline]
    pub fn name_rank(&self, idx: u32) -> u32 {
        self.name_rank[idx as usize]
    }

    /// Looks up an entry by its 64-bit file id (record + sequence).
    pub fn lookup_id(&self, id: u64) -> Option<u32> {
        let (rec, seq) = split_id(id);
        let idx = *self.rec_to_idx.get(usize::try_from(rec).ok()?)?;
        if idx == NONE || self.seq.get(idx as usize) != Some(&seq) {
            return None;
        }
        Some(idx)
    }

    /// Appends the full display path of `idx` (e.g. `C:\Users\a.txt`) to `out`.
    ///
    /// Entries whose parent chain does not reach the root are shown under
    /// `C:\?\`. Chains longer than [`MAX_DEPTH`] are cut off the same way.
    pub fn path_into(&self, idx: u32, out: &mut String) {
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut cur = idx;
        let mut reached_root = false;
        while chain.len() < MAX_DEPTH {
            if cur == ROOT {
                reached_root = true;
                break;
            }
            chain.push(cur);
            match self.entries.get(cur as usize) {
                Some(e) if e.parent != NONE => cur = e.parent,
                _ => break,
            }
        }
        out.push(self.meta.drive);
        out.push_str(":\\");
        if !reached_root {
            out.push_str("?\\");
        }
        for (i, &c) in chain.iter().rev().enumerate() {
            if i > 0 {
                out.push('\\');
            }
            out.push_str(&crate::text::display(self.name(c)));
        }
    }

    /// Full display path of `idx`.
    pub fn path(&self, idx: u32) -> String {
        let mut s = String::new();
        self.path_into(idx, &mut s);
        s
    }

    pub fn memory(&self) -> MemoryBreakdown {
        use std::mem::size_of;
        MemoryBreakdown {
            entries: self.entries.capacity() * size_of::<Entry>(),
            names: self.names.capacity(),
            folded: self.folded.capacity(),
            seq: self.seq.capacity() * 2,
            rec_to_idx: self.rec_to_idx.capacity() * 4,
            name_rank: self.name_rank.capacity() * 4,
            links: self.links.capacity() * size_of::<Link>(),
        }
    }

    /// Number of directory entries (excluding the root).
    pub fn dir_count(&self) -> usize {
        self.entries.iter().skip(1).filter(|e| e.is_dir()).count()
    }

    /// Total bytes of name text (excluding separators).
    pub fn name_bytes(&self) -> usize {
        self.entries.iter().map(|e| e.name_len as usize).sum()
    }
}

/// Breaks parent cycles by detaching one entry of each (it becomes an
/// orphan). A consistent volume has none, but a scan of a live volume can
/// read a folder, see it moved, and then read its new parent; path building
/// would otherwise walk such a loop to the depth limit. Returns how many
/// entries were detached.
pub(crate) fn break_parent_cycles(entries: &mut [Entry]) -> usize {
    // 0 = unseen, 1 = on the current walk, 2 = known to end.
    let mut state = vec![0u8; entries.len()];
    let mut walk: Vec<u32> = Vec::new();
    let mut broken = 0;
    for i in 0..entries.len() {
        let mut cur = i as u32;
        walk.clear();
        loop {
            match state.get(cur as usize) {
                Some(0) => {}
                Some(1) => {
                    // `cur` is on this walk: the last step closed a loop.
                    if let Some(&last) = walk.last() {
                        entries[last as usize].parent = NONE;
                        entries[last as usize].flags |= flags::ORPHAN;
                        broken += 1;
                    }
                    break;
                }
                _ => break,
            }
            state[cur as usize] = 1;
            walk.push(cur);
            let p = entries[cur as usize].parent;
            if p == NONE {
                break;
            }
            cur = p;
        }
        for &w in &walk {
            state[w as usize] = 2;
        }
    }
    broken
}
