//! Builds a [`VolumeIndex`] from (id, parent id, name) records that may
//! arrive in any order.

use rayon::prelude::*;

use crate::error::CoreError;
use crate::index::{flags, split_id, Entry, Link, VolumeIndex, VolumeMeta, NONE, ROOT};
use crate::text;

/// Counters reported after a build.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuildStats {
    pub records: usize,
    pub orphans: usize,
    pub duplicate_ids: usize,
    /// Additional hard-link names added by [`IndexBuilder::push_link`].
    pub links: usize,
}

/// Accumulates records, then resolves parents and ranks names in
/// [`IndexBuilder::finish`].
pub struct IndexBuilder {
    root_record: u64,
    root_seq: u16,
    ids: Vec<u64>,
    parent_ids: Vec<u64>,
    entries: Vec<Entry>,
    names: Vec<u8>,
    folded: Vec<u8>,
    /// Hard-link names waiting for [`IndexBuilder::finish`]: (id, parent id,
    /// start in `link_units`, length).
    link_names: Vec<(u64, u64, u32, u16)>,
    link_units: Vec<u16>,
}

impl IndexBuilder {
    /// `root_id` is the file id of the volume root (record 5 on NTFS). Its
    /// record number identifies children of the root regardless of sequence.
    pub fn new(root_id: u64) -> Self {
        Self::with_capacity(root_id, 0)
    }

    pub fn with_capacity(root_id: u64, entries: usize) -> Self {
        let (root_record, root_seq) = split_id(root_id);
        let mut b = Self {
            root_record,
            root_seq,
            ids: Vec::with_capacity(entries + 1),
            parent_ids: Vec::with_capacity(entries + 1),
            entries: Vec::with_capacity(entries + 1),
            names: Vec::with_capacity(entries * 24),
            folded: Vec::with_capacity(entries * 24),
            link_names: Vec::new(),
            link_units: Vec::new(),
        };
        // Entry 0 is the root, with an empty name.
        b.ids.push(root_id);
        b.parent_ids.push(u64::MAX);
        b.entries.push(Entry {
            name_off: 0,
            parent: NONE,
            name_len: 0,
            flags: flags::DIR,
            _pad: 0,
        });
        b.names.push(0);
        b.folded.push(0);
        b
    }

    /// Number of records pushed so far (excluding the root).
    pub fn len(&self) -> usize {
        self.entries.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Adds one record. `name` is UTF-16 code units. `entry_flags` uses the
    /// bits in [`flags`]; `ORPHAN` and `LOSSY_NAME` are computed here.
    pub fn push<I>(
        &mut self,
        id: u64,
        parent_id: u64,
        name: I,
        entry_flags: u8,
    ) -> Result<(), CoreError>
    where
        I: IntoIterator<Item = u16>,
    {
        let (rec, seq) = split_id(id);
        if rec == self.root_record {
            // The root itself: keep the synthesized entry, remember its sequence.
            self.root_seq = seq;
            self.ids[0] = id;
            return Ok(());
        }
        let start = self.names.len();
        let name_off =
            u32::try_from(start).map_err(|_| CoreError::TooLarge("name arena exceeds 4 GiB"))?;
        let lossy = text::push_utf16(name, &mut self.names, &mut self.folded);
        let len = self.names.len() - start;
        let name_len = match u16::try_from(len) {
            Ok(l) => l,
            Err(_) => {
                self.names.truncate(start);
                self.folded.truncate(start);
                return Err(CoreError::TooLarge("single name longer than 65535 bytes"));
            }
        };
        self.names.push(0);
        self.folded.push(0);
        if self.entries.len() >= NONE as usize {
            return Err(CoreError::TooLarge("more than 4G entries"));
        }
        let keep = flags::DIR | flags::HIDDEN | flags::SYSTEM | flags::REPARSE;
        self.entries.push(Entry {
            name_off,
            parent: NONE,
            name_len,
            flags: (entry_flags & keep) | if lossy { flags::LOSSY_NAME } else { 0 },
            _pad: 0,
        });
        self.ids.push(id);
        self.parent_ids.push(parent_id);
        Ok(())
    }

    /// Adds a name of a file that may have several hard links. Any order,
    /// before or after the file's own [`IndexBuilder::push`]; a name the file
    /// already has is ignored in [`IndexBuilder::finish`]. Directories cannot
    /// have hard links, so this is for files only.
    pub fn push_link(&mut self, id: u64, parent_id: u64, name: &[u16]) -> Result<(), CoreError> {
        let start = u32::try_from(self.link_units.len())
            .map_err(|_| CoreError::TooLarge("hard-link names exceed 4G units"))?;
        let len = u16::try_from(name.len())
            .map_err(|_| CoreError::TooLarge("single name longer than 65535 units"))?;
        self.link_units.extend_from_slice(name);
        self.link_names.push((id, parent_id, start, len));
        Ok(())
    }

    /// Resolves parents, builds the id map and the name order.
    pub fn finish(self, meta: VolumeMeta) -> Result<(VolumeIndex, BuildStats), CoreError> {
        let Self {
            root_record,
            root_seq,
            ids,
            parent_ids,
            mut entries,
            mut names,
            mut folded,
            mut link_names,
            link_units,
        } = self;
        let mut ids = ids;
        let mut parent_ids = parent_ids;
        let n = entries.len();
        let mut stats = BuildStats {
            records: n - 1,
            ..Default::default()
        };

        // Record number -> entry index.
        let max_rec = ids.iter().map(|&id| split_id(id).0).max().unwrap_or(0);
        let max_rec = usize::try_from(max_rec).map_err(|_| CoreError::TooLarge("record number"))?;
        if max_rec > (1usize << 34) {
            return Err(CoreError::Format(format!(
                "implausible record number {max_rec}"
            )));
        }
        // Sized by the largest record number seen, which comes from the
        // volume: fail instead of aborting if it cannot be allocated.
        let mut rec_to_idx: Vec<u32> = Vec::new();
        rec_to_idx
            .try_reserve_exact(max_rec + 1)
            .map_err(|_| CoreError::TooLarge("record map"))?;
        rec_to_idx.resize(max_rec + 1, NONE);
        let mut seq = Vec::with_capacity(n);
        for (i, &id) in ids.iter().enumerate() {
            let (rec, s) = split_id(id);
            let slot = &mut rec_to_idx[rec as usize];
            if *slot != NONE {
                stats.duplicate_ids += 1;
            }
            *slot = i as u32;
            seq.push(if i == 0 { root_seq } else { s });
        }

        // Hard links: every name that the file does not already have becomes
        // an entry of its own, listed in `links` under the file's record.
        // Sorting groups the names of one file, so duplicates are found by
        // looking back over that file's group only.
        link_names.sort_unstable_by_key(|&(id, _, start, _)| (split_id(id).0, start));
        let mut links: Vec<Link> = Vec::new();
        let (mut scratch, mut scratch_folded) = (Vec::new(), Vec::new());
        let mut group_start = 0usize;
        let mut group_rec = u64::MAX;
        for &(id, parent_id, start, len) in &link_names {
            let (rec, s) = split_id(id);
            if rec == root_record {
                continue;
            }
            if rec != group_rec {
                group_rec = rec;
                group_start = links.len();
            }
            let units = &link_units[start as usize..start as usize + len as usize];
            scratch.clear();
            scratch_folded.clear();
            let lossy = text::push_utf16(units.iter().copied(), &mut scratch, &mut scratch_folded);
            let Ok(name_len) = u16::try_from(scratch.len()) else {
                continue;
            };
            let primary = usize::try_from(rec)
                .ok()
                .and_then(|r| rec_to_idx.get(r).copied())
                .filter(|&p| p != NONE);
            let same = |i: u32, entries: &[Entry], names: &[u8], parent_ids: &[u64]| {
                let e = &entries[i as usize];
                let o = e.name_off as usize;
                names[o..o + e.name_len as usize] == scratch[..]
                    && split_id(parent_ids[i as usize]).0 == split_id(parent_id).0
            };
            let mut entry_flags = if lossy { flags::LOSSY_NAME } else { 0 };
            if let Some(p) = primary {
                // A record reused since the name was read: not this file.
                if s != 0 && seq[p as usize] != 0 && seq[p as usize] != s {
                    continue;
                }
                if entries[p as usize].is_dir()
                    || same(p, &entries, &names, &parent_ids)
                    || links[group_start..]
                        .iter()
                        .any(|l| same(l.idx, &entries, &names, &parent_ids))
                {
                    continue;
                }
                entry_flags |= entries[p as usize].flags & (flags::HIDDEN | flags::SYSTEM);
            }
            if entries.len() >= NONE as usize {
                return Err(CoreError::TooLarge("more than 4G entries"));
            }
            let name_off = u32::try_from(names.len())
                .map_err(|_| CoreError::TooLarge("name arena exceeds 4 GiB"))?;
            names.extend_from_slice(&scratch);
            names.push(0);
            folded.extend_from_slice(&scratch_folded);
            folded.push(0);
            let idx = entries.len() as u32;
            entries.push(Entry {
                name_off,
                parent: NONE,
                name_len,
                flags: entry_flags,
                _pad: 0,
            });
            ids.push(id);
            parent_ids.push(parent_id);
            seq.push(s);
            match primary {
                Some(_) => links.push(Link { rec, idx, _pad: 0 }),
                // The file itself was not pushed (created during the scan):
                // this name becomes its first.
                None => {
                    let Ok(r) = usize::try_from(rec) else {
                        continue;
                    };
                    if r > (1usize << 34) {
                        continue;
                    }
                    if r >= rec_to_idx.len() {
                        rec_to_idx
                            .try_reserve(r + 1 - rec_to_idx.len())
                            .map_err(|_| CoreError::TooLarge("record map"))?;
                        rec_to_idx.resize(r + 1, NONE);
                    }
                    rec_to_idx[r] = idx;
                }
            }
        }
        stats.links = links.len();
        stats.records = entries.len() - 1;
        let n = entries.len();

        // Parent links.
        for i in 1..n {
            let (prec, pseq) = split_id(parent_ids[i]);
            let parent = if prec == root_record {
                ROOT
            } else {
                match rec_to_idx.get(prec as usize) {
                    // Sequence 0 means "not tracked" (e.g. synthetic ids).
                    Some(&p)
                        if p != NONE
                            && p as usize != i
                            && (pseq == 0 || seq[p as usize] == pseq) =>
                    {
                        p
                    }
                    _ => NONE,
                }
            };
            let e = &mut entries[i];
            e.parent = parent;
            if parent == NONE {
                e.flags |= flags::ORPHAN;
                stats.orphans += 1;
            }
        }

        stats.orphans += crate::index::break_parent_cycles(&mut entries);

        // Name order: folded name, then original bytes, then index (stable).
        let mut order: Vec<u32> = (0..n as u32).collect();
        {
            let name_of = |i: u32| {
                let e = &entries[i as usize];
                let s = e.name_off as usize;
                (
                    &folded[s..s + e.name_len as usize],
                    &names[s..s + e.name_len as usize],
                )
            };
            order.par_sort_unstable_by(|&a, &b| name_of(a).cmp(&name_of(b)).then(a.cmp(&b)));
        }
        let mut name_rank = vec![0u32; n];
        for (pos, &i) in order.iter().enumerate() {
            name_rank[i as usize] = pos as u32;
        }

        entries.shrink_to_fit();
        names.shrink_to_fit();
        folded.shrink_to_fit();
        Ok((
            VolumeIndex {
                entries,
                names,
                folded,
                seq,
                rec_to_idx,
                name_rank,
                links,
                meta,
                dir_paths: std::sync::OnceLock::new(),
                name_order: std::sync::OnceLock::new(),
            },
            stats,
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::index::ScanMethod;

    pub fn meta(drive: char) -> VolumeMeta {
        VolumeMeta {
            drive,
            volume_serial: 1,
            fs_name: "NTFS".into(),
            method: ScanMethod::Mft,
            journal_id: Some(7),
            next_usn: Some(100),
            indexed_at_unix: 0,
        }
    }

    /// id with record number `rec` and sequence `seq`.
    pub fn id(rec: u64, seq: u16) -> u64 {
        rec | (u64::from(seq) << 48)
    }

    fn u(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    pub const ROOT_ID: u64 = 5 | (5 << 48);

    fn paths(ix: &VolumeIndex) -> Vec<String> {
        let mut v: Vec<String> = (1..ix.len() as u32).map(|i| ix.path(i)).collect();
        v.sort();
        v
    }

    #[test]
    fn children_before_parents_resolve() {
        let mut b = IndexBuilder::new(ROOT_ID);
        // Grandchild first, then child, then a dir under root.
        b.push(id(30, 1), id(20, 1), u("deep.txt"), 0).unwrap();
        b.push(id(20, 1), id(10, 1), u("Sub"), flags::DIR).unwrap();
        b.push(id(10, 1), id(5, 5), u("Users"), flags::DIR).unwrap();
        b.push(
            id(11, 2),
            id(5, 5),
            u("pagefile.sys"),
            flags::HIDDEN | flags::SYSTEM,
        )
        .unwrap();
        let (ix, stats) = b.finish(meta('C')).unwrap();
        assert_eq!(stats.orphans, 0);
        assert_eq!(
            paths(&ix),
            vec![
                "C:\\Users",
                "C:\\Users\\Sub",
                "C:\\Users\\Sub\\deep.txt",
                "C:\\pagefile.sys"
            ]
        );
    }

    #[test]
    fn root_record_in_stream_is_merged() {
        let mut b = IndexBuilder::new(5);
        b.push(id(5, 5), id(5, 5), u("."), flags::DIR).unwrap();
        b.push(id(40, 3), id(5, 5), u("a"), 0).unwrap();
        let (ix, _) = b.finish(meta('D')).unwrap();
        assert_eq!(ix.len(), 2);
        assert_eq!(ix.path(1), "D:\\a");
        assert_eq!(ix.lookup_id(id(5, 5)), Some(ROOT));
    }

    #[test]
    fn missing_or_stale_parent_is_orphan() {
        let mut b = IndexBuilder::new(ROOT_ID);
        b.push(id(10, 1), id(5, 5), u("dir"), flags::DIR).unwrap();
        // Parent record 10 exists but with sequence 1, not 2: stale reference.
        b.push(id(11, 1), id(10, 2), u("stale.txt"), 0).unwrap();
        // Parent record 99 does not exist.
        b.push(id(12, 1), id(99, 1), u("lost.txt"), 0).unwrap();
        let (ix, stats) = b.finish(meta('C')).unwrap();
        assert_eq!(stats.orphans, 2);
        assert_eq!(ix.path(2), "C:\\?\\stale.txt");
        assert_eq!(ix.path(3), "C:\\?\\lost.txt");
        assert!(ix.entry(3).flags & flags::ORPHAN != 0);
    }

    #[test]
    fn cycles_terminate() {
        let mut b = IndexBuilder::new(ROOT_ID);
        b.push(id(10, 1), id(11, 1), u("a"), flags::DIR).unwrap();
        b.push(id(11, 1), id(10, 1), u("b"), flags::DIR).unwrap();
        let (ix, _) = b.finish(meta('C')).unwrap();
        let p = ix.path(1);
        assert!(p.starts_with("C:\\?\\"), "{p}");
    }

    #[test]
    fn self_parent_is_orphan() {
        let mut b = IndexBuilder::new(ROOT_ID);
        b.push(id(10, 1), id(10, 1), u("loop"), flags::DIR).unwrap();
        let (ix, stats) = b.finish(meta('C')).unwrap();
        assert_eq!(stats.orphans, 1);
        assert_eq!(ix.path(1), "C:\\?\\loop");
    }

    #[test]
    fn lookup_checks_sequence() {
        let mut b = IndexBuilder::new(ROOT_ID);
        b.push(id(10, 4), id(5, 5), u("x"), 0).unwrap();
        let (ix, _) = b.finish(meta('C')).unwrap();
        assert_eq!(ix.lookup_id(id(10, 4)), Some(1));
        assert_eq!(ix.lookup_id(id(10, 5)), None);
        assert_eq!(ix.lookup_id(id(1_000_000, 1)), None);
    }

    #[test]
    fn name_rank_is_case_insensitive_order() {
        let mut b = IndexBuilder::new(ROOT_ID);
        for (i, n) in ["beta", "Alpha", "alpha", "Gamma"].iter().enumerate() {
            b.push(id(10 + i as u64, 1), id(5, 5), u(n), 0).unwrap();
        }
        let (ix, _) = b.finish(meta('C')).unwrap();
        let mut by_rank: Vec<u32> = (1..ix.len() as u32).collect();
        by_rank.sort_by_key(|&i| ix.name_rank(i));
        let names: Vec<_> = by_rank
            .iter()
            .map(|&i| String::from_utf8_lossy(ix.name(i)).into_owned())
            .collect();
        assert_eq!(names, ["Alpha", "alpha", "beta", "Gamma"]);
    }

    #[test]
    fn deep_paths_and_unicode() {
        let mut b = IndexBuilder::new(ROOT_ID);
        let mut parent = id(5, 5);
        for d in 0..50u64 {
            let me = id(100 + d, 1);
            b.push(me, parent, u(&format!("d{d}")), flags::DIR).unwrap();
            parent = me;
        }
        b.push(id(500, 1), parent, u("文件.TXT"), 0).unwrap();
        let (ix, _) = b.finish(meta('E')).unwrap();
        let p = ix.path(51);
        assert!(p.starts_with("E:\\d0\\d1\\"));
        assert!(p.ends_with("\\d49\\文件.TXT"));
        assert_eq!(ix.folded_name(51), "文件.txt".as_bytes());
    }
}
