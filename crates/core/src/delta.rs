//! Changes since the base index (SPEC.md §5, decision D4): deleted entries,
//! renamed or moved entries and new entries. The journal thread applies
//! batches to its own `Delta` and publishes clones of it; queries read a
//! published one through a [`crate::snapshot::Snapshot`].
//!
//! Entry ids are stable: a changed base entry keeps its base index (so its
//! children, which point at that index, follow a moved folder for free), and
//! new entries get ids from `base.len()` upwards.

use std::collections::HashMap;

use crate::error::CoreError;
use crate::index::{flags, split_id, VolumeIndex, NONE, ROOT};
use crate::text;

/// What happened to a file id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// The file exists with this name, parent and attributes (create,
    /// rename, move, attribute change, or any other record carrying its
    /// current state). Applying an unchanged state is a no-op.
    Upsert,
    /// The file id no longer exists.
    Delete,
    /// The old name of a rename that a following [`ChangeKind::Upsert`]
    /// completes. Says which name of a hard-linked file is being replaced.
    RenameFrom,
    /// This name of the file no longer exists; its other names do.
    Unlink,
    /// The file has this name next to any others (a hard link was added).
    Link,
    /// A hard link with this name was added or removed (not known which).
    LinkChange,
}

/// One change. The name lives in the owning [`ChangeBatch`].
#[derive(Clone, Copy, Debug)]
pub struct Change {
    pub kind: ChangeKind,
    pub id: u64,
    pub parent_id: u64,
    /// Bits of [`flags`] (`DIR`, `HIDDEN`, `SYSTEM`, `REPARSE`).
    pub flags: u8,
    name: (usize, usize),
}

/// A reusable batch of changes. Names share one UTF-16 buffer, so filling a
/// cleared batch does not allocate per record.
#[derive(Clone, Debug, Default)]
pub struct ChangeBatch {
    changes: Vec<Change>,
    units: Vec<u16>,
}

impl ChangeBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.changes.clear();
        self.units.clear();
    }

    pub fn len(&self) -> usize {
        self.changes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    fn push_named<I>(&mut self, kind: ChangeKind, id: u64, parent_id: u64, name: I, entry_flags: u8)
    where
        I: IntoIterator<Item = u16>,
    {
        let start = self.units.len();
        self.units.extend(name);
        self.changes.push(Change {
            kind,
            id,
            parent_id,
            flags: entry_flags,
            name: (start, self.units.len() - start),
        });
    }

    pub fn push_upsert<I>(&mut self, id: u64, parent_id: u64, name: I, entry_flags: u8)
    where
        I: IntoIterator<Item = u16>,
    {
        self.push_named(ChangeKind::Upsert, id, parent_id, name, entry_flags);
    }

    /// The old name of a rename; the new name follows as an upsert.
    pub fn push_rename_from<I>(&mut self, id: u64, parent_id: u64, name: I)
    where
        I: IntoIterator<Item = u16>,
    {
        self.push_named(ChangeKind::RenameFrom, id, parent_id, name, 0);
    }

    /// One name of the file was removed; the file still exists.
    pub fn push_unlink<I>(&mut self, id: u64, parent_id: u64, name: I)
    where
        I: IntoIterator<Item = u16>,
    {
        self.push_named(ChangeKind::Unlink, id, parent_id, name, 0);
    }

    /// The file has this name in addition to any others.
    pub fn push_link<I>(&mut self, id: u64, parent_id: u64, name: I, entry_flags: u8)
    where
        I: IntoIterator<Item = u16>,
    {
        self.push_named(ChangeKind::Link, id, parent_id, name, entry_flags);
    }

    /// A hard link with this name was added or removed.
    pub fn push_link_change<I>(&mut self, id: u64, parent_id: u64, name: I, entry_flags: u8)
    where
        I: IntoIterator<Item = u16>,
    {
        self.push_named(ChangeKind::LinkChange, id, parent_id, name, entry_flags);
    }

    pub fn push_delete(&mut self, id: u64) {
        self.changes.push(Change {
            kind: ChangeKind::Delete,
            id,
            parent_id: 0,
            flags: 0,
            name: (0, 0),
        });
    }

    /// Changes in order, each with its UTF-16 name.
    pub fn iter(&self) -> impl Iterator<Item = (&Change, &[u16])> {
        self.changes.iter().map(|c| {
            let (s, l) = c.name;
            (c, self.units.get(s..s + l).unwrap_or(&[]))
        })
    }
}

/// Current state of a changed or new entry.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Item {
    pub id: u32,
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u8,
    pub seq: u16,
    /// False once deleted (the slot is reclaimed by compaction).
    pub live: bool,
    /// A base folder whose name or parent changed: the paths of everything
    /// below it changed too.
    pub moved: bool,
}

/// Everything that changed since the base was built. See the module docs.
#[derive(Clone, Debug, Default)]
pub struct Delta {
    base_len: u32,
    next_id: u32,
    /// One bit per base entry: its base data is no longer current (deleted,
    /// or changed and now described by an [`Item`]). Allocated on first use.
    stale: Vec<u64>,
    stale_count: usize,
    items: Vec<Item>,
    live_items: usize,
    /// Entry id -> position in `items` (live items only).
    pos: HashMap<u32, u32>,
    names: Vec<u8>,
    folded: Vec<u8>,
    /// MFT record number -> entry id, for records whose mapping differs from
    /// the base (`NONE` = deleted).
    recs: HashMap<u64, u32>,
    /// MFT record number -> its additional (hard-link) entry ids, for records
    /// whose list differs from the base.
    links: HashMap<u64, Vec<u32>>,
    /// The entry a rename is leaving, until the new-name record arrives.
    renaming: Option<(u64, u32)>,
    applied: u64,
    scratch: Vec<u8>,
    scratch_folded: Vec<u8>,
}

const KEEP_FLAGS: u8 = flags::DIR | flags::HIDDEN | flags::SYSTEM | flags::REPARSE;

impl Delta {
    /// An empty delta over `base`.
    pub fn new(base: &VolumeIndex) -> Self {
        let n = base.len() as u32;
        Self {
            base_len: n,
            next_id: n,
            ..Self::default()
        }
    }

    /// True if nothing differs from the base.
    pub fn is_empty(&self) -> bool {
        self.stale_count == 0 && self.live_items == 0
    }

    /// Number of state-changing changes applied so far.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// Size used by the compaction policy: changed base entries plus items
    /// (live or not; dead ones still occupy memory until compaction).
    pub fn size(&self) -> usize {
        self.stale_count + self.items.len()
    }

    /// Exclusive upper bound of entry ids.
    pub fn id_bound(&self) -> u32 {
        self.next_id
    }

    pub(crate) fn stale_count(&self) -> usize {
        self.stale_count
    }

    pub(crate) fn live_count(&self) -> usize {
        self.live_items
    }

    /// Approximate heap bytes.
    pub fn heap_bytes(&self) -> usize {
        self.stale.capacity() * 8
            + self.items.capacity() * std::mem::size_of::<Item>()
            + self.pos.capacity() * 12
            + self.names.capacity()
            + self.folded.capacity()
            + self.recs.capacity() * 16
            + self.links.capacity() * 40
    }

    /// True if base entry `i` no longer holds current data.
    #[inline]
    pub fn is_stale(&self, i: u32) -> bool {
        self.stale
            .get((i >> 6) as usize)
            .is_some_and(|w| (w >> (i & 63)) & 1 == 1)
    }

    /// True if the current data of `i` is in this delta (or `i` is gone).
    #[inline]
    pub(crate) fn changed(&self, i: u32) -> bool {
        i >= self.base_len || self.is_stale(i)
    }

    #[inline]
    pub(crate) fn item(&self, i: u32) -> Option<&Item> {
        self.pos.get(&i).and_then(|&p| self.items.get(p as usize))
    }

    #[inline]
    pub(crate) fn item_name(&self, it: &Item) -> &[u8] {
        let s = it.name_off as usize;
        &self.names[s..s + it.name_len as usize]
    }

    #[inline]
    pub(crate) fn item_folded(&self, it: &Item) -> &[u8] {
        let s = it.name_off as usize;
        &self.folded[s..s + it.name_len as usize]
    }

    /// Live items (changed base entries and new entries).
    pub(crate) fn live(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|it| it.live)
    }

    pub(crate) fn recs(&self) -> &HashMap<u64, u32> {
        &self.recs
    }

    pub(crate) fn links(&self) -> &HashMap<u64, Vec<u32>> {
        &self.links
    }

    /// Current entry id of MFT record `rec`, if it exists.
    pub(crate) fn current(&self, base: &VolumeIndex, rec: u64) -> Option<u32> {
        if let Some(&g) = self.recs.get(&rec) {
            return (g != NONE).then_some(g);
        }
        let g = base.rec_slot(rec)?;
        if self.is_stale(g) && !self.pos.contains_key(&g) {
            None
        } else {
            Some(g)
        }
    }

    pub(crate) fn seq_of(&self, base: &VolumeIndex, g: u32) -> u16 {
        match self.item(g) {
            Some(it) => it.seq,
            None if g < self.base_len => base.seq(g),
            None => 0,
        }
    }

    fn resolve_parent(&self, base: &VolumeIndex, parent_id: u64) -> u32 {
        let (rec, seq) = split_id(parent_id);
        match self.current(base, rec) {
            Some(ROOT) => ROOT,
            Some(g) if seq == 0 || self.seq_of(base, g) == seq => g,
            _ => NONE,
        }
    }

    fn set_stale(&mut self, g: u32) {
        if g >= self.base_len {
            return;
        }
        if self.stale.is_empty() {
            self.stale = vec![0u64; (self.base_len as usize).div_ceil(64)];
        }
        let w = &mut self.stale[(g >> 6) as usize];
        let bit = 1u64 << (g & 63);
        if *w & bit == 0 {
            *w |= bit;
            self.stale_count += 1;
        }
    }

    fn push_name(&mut self) -> Result<(u32, u16), CoreError> {
        let off = u32::try_from(self.names.len())
            .map_err(|_| CoreError::TooLarge("delta name arena exceeds 4 GiB"))?;
        let len = u16::try_from(self.scratch.len())
            .map_err(|_| CoreError::TooLarge("single name longer than 65535 bytes"))?;
        self.names.extend_from_slice(&self.scratch);
        self.folded.extend_from_slice(&self.scratch_folded);
        self.names.push(0);
        self.folded.push(0);
        Ok((off, len))
    }

    /// Marks entry `g` as gone. The caller updates the record mapping.
    fn drop_entry(&mut self, g: u32) {
        self.set_stale(g);
        if let Some(p) = self.pos.remove(&g) {
            if let Some(it) = self.items.get_mut(p as usize) {
                it.live = false;
                self.live_items -= 1;
            }
        }
    }

    /// Number of additional (hard-link) entries of record `rec`.
    fn extra_count(&self, base: &VolumeIndex, rec: u64) -> usize {
        match self.links.get(&rec) {
            Some(list) => list.len(),
            None => base.extra_links(rec).len(),
        }
    }

    fn extra_at(&self, base: &VolumeIndex, rec: u64, k: usize) -> Option<u32> {
        match self.links.get(&rec) {
            Some(list) => list.get(k).copied(),
            None => base.extra_links(rec).get(k).map(|l| l.idx),
        }
    }

    /// The delta's own list of the additional entries of `rec`, copied from
    /// the base on first change. Only files with several hard links get one.
    fn extras_mut(&mut self, base: &VolumeIndex, rec: u64) -> &mut Vec<u32> {
        self.links
            .entry(rec)
            .or_insert_with(|| base.extra_links(rec).iter().map(|l| l.idx).collect())
    }

    /// Removes every entry of record `rec`, whose first entry is `g`.
    fn remove(&mut self, base: &VolumeIndex, rec: u64, g: u32) {
        self.drop_entry(g);
        let extras = self.extra_count(base, rec);
        if extras > 0 {
            for k in 0..extras {
                if let Some(x) = self.extra_at(base, rec, k) {
                    self.drop_entry(x);
                }
            }
            self.links.insert(rec, Vec::new());
        }
        self.recs.insert(rec, NONE);
    }

    /// True if live entry `g` has this parent and name.
    fn is_entry(&self, base: &VolumeIndex, g: u32, parent: u32, name: &[u8]) -> bool {
        match self.item(g) {
            Some(it) => it.live && it.parent == parent && self.item_name(it) == name,
            None => {
                g < self.base_len
                    && !self.is_stale(g)
                    && base.entry(g).parent == parent
                    && base.name(g) == name
            }
        }
    }

    /// The entry of record `rec` (first entry `first`) with this parent and name.
    fn find(
        &self,
        base: &VolumeIndex,
        rec: u64,
        first: u32,
        parent: u32,
        name: &[u8],
    ) -> Option<u32> {
        if self.is_entry(base, first, parent, name) {
            return Some(first);
        }
        (0..self.extra_count(base, rec))
            .filter_map(|k| self.extra_at(base, rec, k))
            .find(|&x| self.is_entry(base, x, parent, name))
    }

    fn fill_scratch(&mut self, name: &[u16]) -> bool {
        self.scratch.clear();
        self.scratch_folded.clear();
        text::push_utf16(
            name.iter().copied(),
            &mut self.scratch,
            &mut self.scratch_folded,
        )
    }

    /// Applies a batch in order. Returns how many changes altered the state.
    pub fn apply(&mut self, base: &VolumeIndex, batch: &ChangeBatch) -> Result<usize, CoreError> {
        let mut n = 0;
        for (c, name) in batch.iter() {
            let changed = match c.kind {
                ChangeKind::Upsert => self.upsert(base, c.id, c.parent_id, name, c.flags, false)?,
                ChangeKind::Delete => self.delete(base, c.id),
                ChangeKind::RenameFrom => {
                    self.rename_from(base, c.id, c.parent_id, name);
                    false
                }
                ChangeKind::Unlink => self.unlink(base, c.id, c.parent_id, name),
                ChangeKind::Link => {
                    self.renaming = None;
                    self.upsert(base, c.id, c.parent_id, name, c.flags, true)?
                }
                ChangeKind::LinkChange => {
                    self.link_change(base, c.id, c.parent_id, name, c.flags)?
                }
            };
            n += usize::from(changed);
        }
        self.applied += n as u64;
        Ok(n)
    }

    /// `add_link`: the name is known to exist next to the file's other names
    /// (a hard link was added), so it never replaces one of them.
    fn upsert(
        &mut self,
        base: &VolumeIndex,
        id: u64,
        parent_id: u64,
        name: &[u16],
        entry_flags: u8,
        add_link: bool,
    ) -> Result<bool, CoreError> {
        let (rec, seq) = split_id(id);
        let renamed = self
            .renaming
            .take()
            .filter(|&(r, _)| r == rec)
            .map(|(_, g)| g);
        let mut existing = self.current(base, rec);
        if existing == Some(ROOT) {
            return Ok(false);
        }
        if let Some(g) = existing {
            // Record reused for a different file: the old one is gone.
            if seq != 0 && self.seq_of(base, g) != seq {
                self.remove(base, rec, g);
                existing = None;
            }
        }
        let mut parent = self.resolve_parent(base, parent_id);
        if existing.is_some() && existing == Some(parent) {
            parent = NONE;
        }
        let lossy = self.fill_scratch(name);
        let fl = (entry_flags & KEEP_FLAGS)
            | if lossy { flags::LOSSY_NAME } else { 0 }
            | if parent == NONE { flags::ORPHAN } else { 0 };

        // Which entry of the file this record describes. A file with one name
        // (the usual case) is that entry, whatever the record says: the
        // record carries the file's current state. A file with several hard
        // links is the entry with this name, else the one a rename just left,
        // else a name not seen before, which is added.
        let target = match existing {
            None => None,
            Some(g) if fl & flags::DIR != 0 => Some(g),
            Some(g) if !add_link && self.extra_count(base, rec) == 0 => Some(g),
            Some(g) => {
                let found = self.find(base, rec, g, parent, &self.scratch);
                if add_link {
                    found
                } else {
                    found.or(renamed)
                }
            }
        };

        match target {
            Some(g) => {
                if let Some(&p) = self.pos.get(&g) {
                    let it = self.items[p as usize];
                    let same_name = self.item_name(&it) == self.scratch.as_slice();
                    if same_name && it.parent == parent && it.flags == fl {
                        return Ok(false);
                    }
                    let (name_off, name_len) = if same_name {
                        (it.name_off, it.name_len)
                    } else {
                        self.push_name()?
                    };
                    let moved = g < self.base_len
                        && fl & flags::DIR != 0
                        && (base.name(g) != self.scratch.as_slice()
                            || base.entry(g).parent != parent);
                    self.items[p as usize] = Item {
                        parent,
                        name_off,
                        name_len,
                        flags: fl,
                        moved,
                        ..it
                    };
                } else {
                    let e = *base.entry(g);
                    let same_name = base.name(g) == self.scratch.as_slice();
                    if same_name && e.parent == parent && e.flags == fl {
                        return Ok(false);
                    }
                    let moved = fl & flags::DIR != 0 && (!same_name || e.parent != parent);
                    let (name_off, name_len) = self.push_name()?;
                    self.set_stale(g);
                    self.insert_item(Item {
                        id: g,
                        parent,
                        name_off,
                        name_len,
                        flags: fl,
                        seq: base.seq(g),
                        live: true,
                        moved,
                    });
                }
            }
            None => {
                if self.next_id == NONE {
                    return Err(CoreError::TooLarge("more than 4G entries"));
                }
                let g = self.next_id;
                self.next_id += 1;
                let (name_off, name_len) = self.push_name()?;
                self.insert_item(Item {
                    id: g,
                    parent,
                    name_off,
                    name_len,
                    flags: fl,
                    seq,
                    live: true,
                    moved: false,
                });
                if existing.is_some() {
                    self.extras_mut(base, rec).push(g);
                } else {
                    self.recs.insert(rec, g);
                }
            }
        }
        Ok(true)
    }

    fn insert_item(&mut self, it: Item) {
        self.pos.insert(it.id, self.items.len() as u32);
        self.items.push(it);
        self.live_items += 1;
    }

    fn delete(&mut self, base: &VolumeIndex, id: u64) -> bool {
        self.renaming = None;
        let (rec, seq) = split_id(id);
        let Some(g) = self.current(base, rec) else {
            return false;
        };
        if g == ROOT || (seq != 0 && self.seq_of(base, g) != seq) {
            return false;
        }
        self.remove(base, rec, g);
        true
    }

    /// The first entry of the file `id` and, if it has one, its entry with
    /// this parent and name. `None` if the file is not in the index.
    fn locate(
        &mut self,
        base: &VolumeIndex,
        id: u64,
        parent_id: u64,
        name: &[u16],
    ) -> Option<(u64, u32, Option<u32>)> {
        let (rec, seq) = split_id(id);
        let first = self.current(base, rec)?;
        if first == ROOT || (seq != 0 && self.seq_of(base, first) != seq) {
            return None;
        }
        let parent = self.resolve_parent(base, parent_id);
        self.fill_scratch(name);
        Some((
            rec,
            first,
            self.find(base, rec, first, parent, &self.scratch),
        ))
    }

    /// The old name of a rename. Only matters for a file with several hard
    /// links: it says which of its names the new-name record replaces.
    fn rename_from(&mut self, base: &VolumeIndex, id: u64, parent_id: u64, name: &[u16]) {
        self.renaming = None;
        if self.extra_count(base, split_id(id).0) == 0 {
            return;
        }
        if let Some((rec, _, Some(g))) = self.locate(base, id, parent_id, name) {
            self.renaming = Some((rec, g));
        }
    }

    /// Removes entry `g` of record `rec` (first entry `first`), keeping the
    /// file's other names.
    fn unlink_found(&mut self, base: &VolumeIndex, rec: u64, first: u32, g: u32) {
        if self.extra_count(base, rec) == 0 {
            self.remove(base, rec, first);
        } else if g == first {
            let promoted = self.extras_mut(base, rec).remove(0);
            self.recs.insert(rec, promoted);
            self.drop_entry(first);
        } else {
            self.extras_mut(base, rec).retain(|&x| x != g);
            self.drop_entry(g);
        }
    }

    /// This name of the file no longer exists.
    fn unlink(&mut self, base: &VolumeIndex, id: u64, parent_id: u64, name: &[u16]) -> bool {
        self.renaming = None;
        match self.locate(base, id, parent_id, name) {
            Some((rec, first, Some(g))) => {
                self.unlink_found(base, rec, first, g);
                true
            }
            _ => false,
        }
    }

    /// A hard link was added or removed, and it is not known which: a name
    /// the index has is removed (unless it is the file's only one), a name it
    /// does not have is added.
    fn link_change(
        &mut self,
        base: &VolumeIndex,
        id: u64,
        parent_id: u64,
        name: &[u16],
        entry_flags: u8,
    ) -> Result<bool, CoreError> {
        self.renaming = None;
        match self.locate(base, id, parent_id, name) {
            Some((rec, first, Some(g))) => {
                if self.extra_count(base, rec) == 0 {
                    return Ok(false);
                }
                self.unlink_found(base, rec, first, g);
                Ok(true)
            }
            _ => self.upsert(base, id, parent_id, name, entry_flags, true),
        }
    }
}
