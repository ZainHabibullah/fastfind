//! Folded full paths of every directory, built once per index on first use
//! (by `path:` terms and path sorting) and cached. SPEC.md §7.

use crate::index::{VolumeIndex, MAX_DEPTH, NONE, ROOT};
use crate::text::fold_char;

const UNBUILT: u32 = u32::MAX;

/// Folded paths of directories, e.g. `c:\users\me`. The root is `c:`.
#[derive(Clone, Debug, Default)]
pub struct DirPaths {
    arena: Vec<u8>,
    /// Per entry: (offset, len) into `arena`; only directories are filled.
    span: Vec<(u32, u32)>,
    /// Prefix used for entries whose parent chain does not reach the root.
    orphan: (u32, u32),
    /// Per entry: position of the folder in path order (dirs and root only).
    ranks: std::sync::OnceLock<Vec<u32>>,
    /// Child folders per folder (CSR), in name order.
    tree: std::sync::OnceLock<(Vec<u32>, Vec<u32>)>,
    /// Folders in path order.
    by_rank: std::sync::OnceLock<Vec<u32>>,
}

/// Cap on the folder-path arena (1 GiB; a real 1.3M-entry volume uses
/// about 17 MiB).
const MAX_ARENA_BYTES: usize = 1 << 30;

impl DirPaths {
    pub fn build(ix: &VolumeIndex) -> Self {
        let n = ix.len();
        let mut span = vec![(UNBUILT, 0u32); n];
        let mut arena: Vec<u8> = Vec::with_capacity(n * 8);
        let drive = fold_char(ix.meta().drive);
        let mut b = [0u8; 4];
        arena.extend_from_slice(drive.encode_utf8(&mut b).as_bytes());
        arena.push(b':');
        span[ROOT as usize] = (0, arena.len() as u32);
        let orphan_start = arena.len();
        arena.extend_from_within(..span[0].1 as usize);
        arena.extend_from_slice(b"\\?");
        let orphan = (orphan_start as u32, (arena.len() - orphan_start) as u32);

        let entries = ix.entries();
        let mut stack: Vec<u32> = Vec::with_capacity(64);
        for i in 1..n as u32 {
            if !entries[i as usize].is_dir() || span[i as usize].0 != UNBUILT {
                continue;
            }
            stack.clear();
            let mut cur = i;
            let mut base = loop {
                let s = span[cur as usize];
                if s.0 != UNBUILT {
                    break s;
                }
                stack.push(cur);
                let p = entries[cur as usize].parent;
                if p == NONE || stack.len() > MAX_DEPTH {
                    break orphan;
                }
                cur = p;
            };
            while let Some(c) = stack.pop() {
                let start = arena.len();
                let (o, l) = (base.0 as usize, base.1 as usize);
                // Offsets are 32-bit and the table is a cache: past the cap
                // (far beyond any real volume) folders are filed as orphans
                // instead of growing it.
                if start + l + 1 + ix.folded_name(c).len() > MAX_ARENA_BYTES {
                    span[c as usize] = orphan;
                    base = orphan;
                    continue;
                }
                arena.extend_from_within(o..o + l);
                arena.push(b'\\');
                arena.extend_from_slice(ix.folded_name(c));
                let s = (start as u32, (arena.len() - start) as u32);
                span[c as usize] = s;
                base = s;
            }
        }
        arena.shrink_to_fit();
        DirPaths {
            arena,
            span,
            orphan,
            ranks: std::sync::OnceLock::new(),
            tree: std::sync::OnceLock::new(),
            by_rank: std::sync::OnceLock::new(),
        }
    }

    fn slice(&self, s: (u32, u32)) -> &[u8] {
        &self.arena[s.0 as usize..(s.0 + s.1) as usize]
    }

    /// Folded path of directory `idx` (empty if `idx` is not a directory).
    pub fn dir(&self, idx: u32) -> &[u8] {
        match self.span.get(idx as usize) {
            Some(&s) if s.0 != UNBUILT => self.slice(s),
            _ => &[],
        }
    }

    /// Folded path of the folder containing `idx`.
    pub fn parent_of<'a>(&'a self, ix: &VolumeIndex, idx: u32) -> &'a [u8] {
        let p = ix.entry(idx).parent;
        if p == NONE {
            self.slice(self.orphan)
        } else {
            self.dir(p)
        }
    }

    pub fn orphan_prefix(&self) -> &[u8] {
        self.slice(self.orphan)
    }

    pub fn heap_bytes(&self) -> usize {
        self.arena.capacity()
            + self.span.capacity() * 8
            + self.ranks.get().map_or(0, |r| r.capacity() * 4)
            + self.by_rank.get().map_or(0, |r| r.capacity() * 4)
            + self
                .tree
                .get()
                .map_or(0, |(s, c)| (s.capacity() + c.capacity()) * 4)
    }

    /// Child folders of every folder, in name order, as CSR arrays
    /// `(start, children)`: the children of `d` are
    /// `children[start[d]..start[d + 1]]`. Built on first call in O(n).
    pub fn dir_children(&self, ix: &VolumeIndex) -> (&[u32], &[u32]) {
        let (s, c) = self.tree.get_or_init(|| {
            let n = ix.len();
            let entries = ix.entries();
            let by_name = ix.name_order();
            let child_dir = |i: u32| {
                let e = &entries[i as usize];
                (i != ROOT && e.is_dir() && e.parent != NONE).then_some(e.parent)
            };
            let mut start = vec![0u32; n + 1];
            for &i in by_name {
                if let Some(p) = child_dir(i) {
                    start[p as usize + 1] += 1;
                }
            }
            for k in 1..=n {
                start[k] += start[k - 1];
            }
            let mut fill = start.clone();
            let mut children = vec![0u32; start[n] as usize];
            for &i in by_name {
                if let Some(p) = child_dir(i) {
                    children[fill[p as usize] as usize] = i;
                    fill[p as usize] += 1;
                }
            }
            (start, children)
        });
        (s, c)
    }

    /// Per entry: position of that folder in path order (only meaningful for
    /// folders and the root). `ix` must be the index this table was built from.
    ///
    /// Path order compares component by component, which is exactly a
    /// depth-first walk from the root with siblings in name order, so this is
    /// O(n) instead of sorting path strings. Folders not reachable from the
    /// root (orphans, cycles) come last, in name order.
    pub fn dir_ranks(&self, ix: &VolumeIndex) -> &[u32] {
        self.ranks.get_or_init(|| {
            let n = ix.len();
            let entries = ix.entries();
            let is_dir = |i: u32| i == ROOT || entries[i as usize].is_dir();
            let (start, children) = self.dir_children(ix);
            let mut ranks = vec![u32::MAX; n];
            let mut next = 0u32;
            let mut stack: Vec<u32> = Vec::with_capacity(256);
            let roots =
                std::iter::once(ROOT).chain(ix.name_order().iter().copied().filter(|&i| is_dir(i)));
            for r in roots {
                if ranks[r as usize] != u32::MAX {
                    continue;
                }
                stack.push(r);
                while let Some(d) = stack.pop() {
                    if ranks[d as usize] != u32::MAX {
                        continue;
                    }
                    ranks[d as usize] = next;
                    next += 1;
                    let (s, e) = (start[d as usize] as usize, start[d as usize + 1] as usize);
                    stack.extend(children[s..e].iter().rev());
                }
            }
            ranks
        })
    }

    /// Folders (and the root) in path order: the inverse of [`Self::dir_ranks`].
    pub fn dirs_by_rank(&self, ix: &VolumeIndex) -> &[u32] {
        self.by_rank.get_or_init(|| {
            let ranks = self.dir_ranks(ix);
            let count = ranks.iter().filter(|&&r| r != u32::MAX).count();
            let mut v = vec![NONE; count];
            for (i, &r) in ranks.iter().enumerate() {
                if let Some(slot) = v.get_mut(r as usize) {
                    *slot = i as u32;
                }
            }
            v
        })
    }

    /// Path-order key of entry `idx`: its folder's rank, then its name rank.
    /// Entries without a reachable folder sort last.
    #[inline]
    pub fn path_key(&self, ix: &VolumeIndex, idx: u32) -> u64 {
        let p = ix.entry(idx).parent;
        let folder = if p == NONE {
            u32::MAX
        } else {
            self.dir_ranks(ix)
                .get(p as usize)
                .copied()
                .unwrap_or(u32::MAX)
        };
        (u64::from(folder) << 32) | u64::from(ix.name_rank(idx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::tests::{id, meta, ROOT_ID};
    use crate::builder::IndexBuilder;
    use crate::flags;

    #[test]
    fn builds_folded_dir_paths_out_of_order() {
        let mut b = IndexBuilder::new(ROOT_ID);
        b.push(id(30, 1), id(20, 1), "File.TXT".encode_utf16(), 0)
            .unwrap();
        b.push(id(20, 1), id(10, 1), "Sub".encode_utf16(), flags::DIR)
            .unwrap();
        b.push(id(10, 1), id(5, 5), "Users".encode_utf16(), flags::DIR)
            .unwrap();
        b.push(id(40, 1), id(99, 1), "Lost".encode_utf16(), flags::DIR)
            .unwrap();
        let (ix, _) = b.finish(meta('C')).unwrap();
        let dp = DirPaths::build(&ix);
        assert_eq!(dp.dir(0), b"c:");
        assert_eq!(dp.dir(2), b"c:\\users\\sub");
        assert_eq!(dp.dir(3), b"c:\\users");
        assert_eq!(dp.dir(1), b"");
        assert_eq!(dp.parent_of(&ix, 1), b"c:\\users\\sub");
        assert_eq!(dp.dir(4), b"c:\\?\\lost");
        // Folder order: c: < c:\users < c:\users\sub, then unreachable folders.
        let r = dp.dir_ranks(&ix);
        assert!(r[0] < r[3] && r[3] < r[2] && r[2] < r[4]);
        assert!(dp.path_key(&ix, 1) > dp.path_key(&ix, 2));
    }
}
