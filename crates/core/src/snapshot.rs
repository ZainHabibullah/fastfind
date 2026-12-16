//! An immutable view of one volume: base index plus delta (SPEC.md §5).
//!
//! Queries hold an `Arc<Snapshot>` for as long as they need its entry ids,
//! so a journal thread publishing a newer snapshot never invalidates them.
//! Derived data that depends on the delta (sort keys of changed entries,
//! paths of moved folders) is computed on first use and cached here, so its
//! cost is proportional to the delta, not to the volume.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use crate::delta::Delta;
use crate::index::{flags, split_id, VolumeIndex, VolumeMeta, MAX_DEPTH, NONE, ROOT};

/// Folded paths of folders whose path differs from the base: changed or new
/// folders and everything below a moved or renamed base folder.
#[derive(Debug, Default)]
struct PathOverlay {
    arena: Vec<u8>,
    span: HashMap<u32, (u32, u32)>,
}

impl PathOverlay {
    fn get(&self, g: u32) -> Option<&[u8]> {
        self.span
            .get(&g)
            .map(|&(o, l)| &self.arena[o as usize..(o + l) as usize])
    }
}

/// Base index + delta, published as one unit. See the module docs.
#[derive(Debug)]
pub struct Snapshot {
    base: Arc<VolumeIndex>,
    delta: Arc<Delta>,
    has_delta: bool,
    generation: u64,
    position: Option<i64>,
    name_keys: OnceLock<HashMap<u32, u64>>,
    paths: OnceLock<PathOverlay>,
    dir_keys: OnceLock<HashMap<u32, u64>>,
}

impl From<VolumeIndex> for Snapshot {
    fn from(ix: VolumeIndex) -> Self {
        Self::new(Arc::new(ix))
    }
}

impl Snapshot {
    /// A snapshot of `base` with no changes.
    pub fn new(base: Arc<VolumeIndex>) -> Self {
        let delta = Arc::new(Delta::new(&base));
        let position = base.meta().next_usn;
        Self::with_delta(base, delta, 0, position)
    }

    /// A snapshot of `base` with `delta` applied. `position` is the journal
    /// position (next USN) this state reflects.
    pub fn with_delta(
        base: Arc<VolumeIndex>,
        delta: Arc<Delta>,
        generation: u64,
        position: Option<i64>,
    ) -> Self {
        Self {
            has_delta: !delta.is_empty(),
            base,
            delta,
            generation,
            position,
            name_keys: OnceLock::new(),
            paths: OnceLock::new(),
            dir_keys: OnceLock::new(),
        }
    }

    pub fn base(&self) -> &Arc<VolumeIndex> {
        &self.base
    }

    pub fn delta(&self) -> &Arc<Delta> {
        &self.delta
    }

    pub fn meta(&self) -> &VolumeMeta {
        self.base.meta()
    }

    /// Incremented on every publish by the owning updater.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Journal position (next USN) this snapshot reflects.
    pub fn position(&self) -> Option<i64> {
        self.position
    }

    /// Number of live entries, excluding the root.
    pub fn live_len(&self) -> usize {
        (self.base.len().saturating_sub(1) + self.delta.live_count())
            .saturating_sub(self.delta.stale_count())
    }

    /// Exclusive upper bound of entry ids.
    pub fn id_bound(&self) -> u32 {
        self.delta.id_bound()
    }

    #[inline]
    pub(crate) fn delta_if_any(&self) -> Option<&Delta> {
        self.has_delta.then_some(&*self.delta)
    }

    #[inline]
    fn changed(&self, i: u32) -> bool {
        self.has_delta && self.delta.changed(i)
    }

    /// True if entry `i` exists in this snapshot.
    pub fn contains(&self, i: u32) -> bool {
        if self.changed(i) {
            self.delta.item(i).is_some()
        } else {
            (i as usize) < self.base.len()
        }
    }

    /// Raw WTF-8 name of `i` (empty if `i` does not exist).
    #[inline]
    pub fn name(&self, i: u32) -> &[u8] {
        if self.changed(i) {
            return self
                .delta
                .item(i)
                .map_or(&[], |it| self.delta.item_name(it));
        }
        self.base.name(i)
    }

    /// Case-folded name of `i` (empty if `i` does not exist).
    #[inline]
    pub fn folded_name(&self, i: u32) -> &[u8] {
        if self.changed(i) {
            return self
                .delta
                .item(i)
                .map_or(&[], |it| self.delta.item_folded(it));
        }
        self.base.folded_name(i)
    }

    /// Flag bits of `i` (see [`flags`]).
    #[inline]
    pub fn flags(&self, i: u32) -> u8 {
        if self.changed(i) {
            return self.delta.item(i).map_or(0, |it| it.flags);
        }
        self.base.entry(i).flags
    }

    #[inline]
    pub fn is_dir(&self, i: u32) -> bool {
        i == ROOT || self.flags(i) & flags::DIR != 0
    }

    /// Parent id of `i`, or [`NONE`].
    #[inline]
    pub fn parent(&self, i: u32) -> u32 {
        if self.changed(i) {
            return self.delta.item(i).map_or(NONE, |it| it.parent);
        }
        self.base.entry(i).parent
    }

    /// Looks up an entry by its 64-bit file id (record + sequence).
    pub fn lookup_id(&self, id: u64) -> Option<u32> {
        let (rec, seq) = split_id(id);
        let g = self.delta.current(&self.base, rec)?;
        (self.delta.seq_of(&self.base, g) == seq).then_some(g)
    }

    /// Appends the full display path of `i` (e.g. `C:\Users\a.txt`).
    /// Entries whose parent chain does not reach the root show as `C:\?\…`.
    pub fn path_into(&self, i: u32, out: &mut String) {
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut cur = i;
        let mut reached_root = false;
        while chain.len() < MAX_DEPTH {
            if cur == ROOT {
                reached_root = true;
                break;
            }
            if cur == NONE || !self.contains(cur) {
                break;
            }
            chain.push(cur);
            cur = self.parent(cur);
        }
        out.push(self.meta().drive);
        out.push_str(":\\");
        if !reached_root {
            out.push_str("?\\");
        }
        for (k, &c) in chain.iter().rev().enumerate() {
            if k > 0 {
                out.push('\\');
            }
            out.push_str(&crate::text::display(self.name(c)));
        }
    }

    /// Full display path of `i`.
    pub fn path(&self, i: u32) -> String {
        let mut s = String::new();
        self.path_into(i, &mut s);
        s
    }

    // ------------------------------------------------------------ sort keys

    /// Name-order key: base entries use their presorted rank; changed and
    /// new entries are slotted between base ranks by binary search.
    #[inline]
    pub(crate) fn name_key(&self, i: u32) -> u64 {
        if self.changed(i) {
            return self.name_keys().get(&i).copied().unwrap_or(u64::MAX);
        }
        (u64::from(self.base.name_rank(i)) + 1) << 32
    }

    fn name_keys(&self) -> &HashMap<u32, u64> {
        self.name_keys.get_or_init(|| {
            let base = &*self.base;
            let mut ids: Vec<u32> = self.delta.live().map(|it| it.id).collect();
            let key = |g: u32| (self.folded_name(g), self.name(g));
            ids.sort_by(|&a, &b| key(a).cmp(&key(b)));
            let order = base.name_order();
            ids.iter()
                .enumerate()
                .map(|(sub, &g)| {
                    let k = key(g);
                    let ins = order.partition_point(|&b| (base.folded_name(b), base.name(b)) < k);
                    (g, ((ins as u64) << 32) | (sub as u64 + 1))
                })
                .collect()
        })
    }

    /// Folded path of folder `p` in this snapshot (`p` = [`NONE`] gives the
    /// orphan prefix `c:\?`).
    pub(crate) fn dir_path(&self, p: u32) -> &[u8] {
        let dp = self.base.dir_paths();
        if p == NONE {
            return dp.orphan_prefix();
        }
        if self.has_delta {
            if let Some(s) = self.paths().get(p) {
                return s;
            }
        }
        dp.dir(p)
    }

    /// Folders whose path differs from the base, with their folded paths.
    pub(crate) fn changed_dirs(&self) -> impl Iterator<Item = (u32, &[u8])> {
        let ov = if self.has_delta {
            Some(self.paths())
        } else {
            None
        };
        ov.into_iter().flat_map(|ov| {
            ov.span
                .iter()
                .map(|(&g, &(o, l))| (g, &ov.arena[o as usize..(o + l) as usize]))
        })
    }

    fn paths(&self) -> &PathOverlay {
        self.paths.get_or_init(|| self.build_paths())
    }

    fn build_paths(&self) -> PathOverlay {
        let base = &*self.base;
        let d = &*self.delta;
        let dp = base.dir_paths();
        let mut affected: HashSet<u32> = HashSet::new();
        let mut stack: Vec<u32> = Vec::new();
        for it in d.live().filter(|it| it.flags & flags::DIR != 0) {
            affected.insert(it.id);
            if it.moved {
                stack.push(it.id);
            }
        }
        if !stack.is_empty() {
            // Every base folder below a moved folder has a new path.
            let (start, children) = dp.dir_children(base);
            let mut seen: HashSet<u32> = stack.iter().copied().collect();
            while let Some(x) = stack.pop() {
                let Some(&s) = start.get(x as usize) else {
                    continue;
                };
                let e = start.get(x as usize + 1).copied().unwrap_or(s);
                for &c in &children[s as usize..e as usize] {
                    if seen.insert(c) {
                        stack.push(c);
                        if !d.is_stale(c) || d.item(c).is_some() {
                            affected.insert(c);
                        }
                    }
                }
            }
        }

        let mut ov = PathOverlay::default();
        let mut chain: Vec<u32> = Vec::new();
        for &g in &affected {
            if ov.span.contains_key(&g) {
                continue;
            }
            chain.clear();
            let mut cur = g;
            // Walk up to a folder whose path is known.
            let prefix: Option<(u32, u32)> = loop {
                if let Some(&s) = ov.span.get(&cur) {
                    break Some(s);
                }
                if cur == NONE || chain.len() > MAX_DEPTH {
                    break None;
                }
                if !affected.contains(&cur) {
                    let start = ov.arena.len() as u32;
                    ov.arena.extend_from_slice(dp.dir(cur));
                    break Some((start, ov.arena.len() as u32 - start));
                }
                chain.push(cur);
                cur = self.parent(cur);
            };
            let mut prev = prefix.unwrap_or_else(|| {
                let start = ov.arena.len() as u32;
                ov.arena.extend_from_slice(dp.orphan_prefix());
                (start, ov.arena.len() as u32 - start)
            });
            while let Some(c) = chain.pop() {
                let start = ov.arena.len();
                ov.arena
                    .extend_from_within(prev.0 as usize..(prev.0 + prev.1) as usize);
                ov.arena.push(b'\\');
                ov.arena.extend_from_slice(self.folded_name(c));
                prev = (start as u32, (ov.arena.len() - start) as u32);
                ov.span.insert(c, prev);
            }
        }
        ov
    }

    /// Path-order key of folder `p`: base folders use their precomputed rank;
    /// folders whose path changed are slotted in by binary search.
    pub(crate) fn dir_key(&self, p: u32) -> u64 {
        if p == NONE {
            return u64::MAX;
        }
        if self.has_delta {
            if let Some(&k) = self.dir_keys().get(&p) {
                return k;
            }
        }
        let dp = self.base.dir_paths();
        match dp.dir_ranks(&self.base).get(p as usize) {
            Some(&r) if r != u32::MAX => (u64::from(r) + 1) << 32,
            _ => u64::MAX,
        }
    }

    fn dir_keys(&self) -> &HashMap<u32, u64> {
        self.dir_keys.get_or_init(|| {
            let base = &*self.base;
            let dp = base.dir_paths();
            let ov = self.paths();
            let orphan = dp.orphan_prefix();
            let mut ids: Vec<u32> = ov.span.keys().copied().collect();
            let path = |g: u32| ov.get(g).unwrap_or(&[]);
            ids.sort_by(|&a, &b| cmp_path(orphan, path(a), path(b)));
            let by_rank = dp.dirs_by_rank(base);
            ids.iter()
                .enumerate()
                .map(|(sub, &g)| {
                    let p = path(g);
                    let ins = by_rank
                        .partition_point(|&d| cmp_path(orphan, dp.dir(d), p) == Ordering::Less);
                    (g, ((ins as u64) << 32) | (sub as u64 + 1))
                })
                .collect()
        })
    }
}

/// Compares folded folder paths the way folder ranks order them: component
/// by component (a folder before its contents), folders under the orphan
/// prefix last.
fn cmp_path(orphan: &[u8], a: &[u8], b: &[u8]) -> Ordering {
    let class =
        |p: &[u8]| p.starts_with(orphan) && (p.len() == orphan.len() || p[orphan.len()] == b'\\');
    class(a)
        .cmp(&class(b))
        .then_with(|| a.split(|&c| c == b'\\').cmp(b.split(|&c| c == b'\\')))
}
