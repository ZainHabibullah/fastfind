//! Substring scan over the folded name arena (Phase 1). The full query
//! language arrives in Phase 2; see SPEC.md §7.

use std::sync::atomic::{AtomicBool, Ordering};

use memchr::memmem;
use rayon::prelude::*;

use crate::index::{VolumeIndex, ROOT};
use crate::text;

/// Target chunk size for parallel scans. Chunks end on a name separator.
const CHUNK: usize = 256 * 1024;

/// Splits `arena` into ranges of roughly [`CHUNK`] bytes that end just after
/// a NUL separator, so no name straddles two chunks.
fn chunks(arena: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::with_capacity(arena.len() / CHUNK + 1);
    let mut start = 0;
    while start < arena.len() {
        let tentative = (start + CHUNK).min(arena.len());
        let end = match memchr::memchr(0, &arena[tentative..]) {
            Some(off) => tentative + off + 1,
            None => arena.len(),
        };
        out.push((start, end));
        start = end;
    }
    out
}

/// Returns every entry (except the root) whose name contains `query`,
/// case-insensitively, in index order. Returns early with a partial result
/// if `cancel` becomes true.
pub fn find_substring(ix: &VolumeIndex, query: &str, cancel: Option<&AtomicBool>) -> Vec<u32> {
    let folded_query = text::fold_str(query);
    find_literal(ix, folded_query.as_bytes(), cancel, |_| true).unwrap_or_default()
}

/// Scans the folded arena for `needle` (already folded) in parallel and
/// returns, in index order, every entry (except the root) whose folded name
/// contains it and for which `accept` returns true. Returns `None` if
/// `cancel` was set during the scan.
pub fn find_literal<F>(
    ix: &VolumeIndex,
    needle: &[u8],
    cancel: Option<&AtomicBool>,
    accept: F,
) -> Option<Vec<u32>>
where
    F: Fn(u32) -> bool + Sync,
{
    let n = ix.len() as u32;
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if needle.is_empty() {
        let v: Vec<u32> = (1..n).into_par_iter().filter(|&i| accept(i)).collect();
        return if cancelled() { None } else { Some(v) };
    }
    if needle.contains(&0) {
        return Some(Vec::new());
    }
    let arena = ix.folded_arena();
    let entries = ix.entries();
    let finder = memmem::Finder::new(needle);
    let v: Vec<u32> = chunks(arena)
        .into_par_iter()
        .map(|(start, end)| {
            let mut hits = Vec::new();
            if cancelled() {
                return hits;
            }
            // Entries are in arena order: find the first entry of the chunk,
            // then only search forward from the previous hit.
            let mut cur = entries.partition_point(|e| (e.name_off as usize) < start);
            let mut pos = start;
            while pos < end {
                let Some(off) = finder.find(&arena[pos..end]) else {
                    break;
                };
                let hit = pos + off;
                // Last entry starting at or before `hit`, searching from `cur`.
                let Some(idx) = (cur
                    + entries[cur..].partition_point(|e| e.name_off as usize <= hit))
                .checked_sub(1) else {
                    pos = hit + 1;
                    continue;
                };
                let e = &entries[idx];
                if idx as u32 != ROOT && accept(idx as u32) {
                    hits.push(idx as u32);
                }
                // Skip to the end of this name: one hit per entry.
                // `max` keeps the scan moving even if the arena were malformed.
                pos = (e.name_off as usize + e.name_len as usize + 1).max(hit + 1);
                cur = idx + 1;
            }
            hits
        })
        .flatten_iter()
        .collect();
    if cancelled() {
        None
    } else {
        Some(v)
    }
}

/// Sorts `ids` by name order and keeps at most `limit`.
pub fn sort_by_name(ix: &VolumeIndex, ids: &mut Vec<u32>, limit: Option<usize>) {
    match limit {
        Some(l) if l < ids.len() => {
            ids.select_nth_unstable_by_key(l, |&i| ix.name_rank(i));
            ids.truncate(l);
            ids.sort_unstable_by_key(|&i| ix.name_rank(i));
        }
        _ => ids.sort_unstable_by_key(|&i| ix.name_rank(i)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::tests::{id, meta, ROOT_ID};
    use crate::builder::IndexBuilder;

    fn build(names: &[&str]) -> VolumeIndex {
        let mut b = IndexBuilder::new(ROOT_ID);
        for (i, n) in names.iter().enumerate() {
            b.push(id(100 + i as u64, 1), id(5, 5), n.encode_utf16(), 0)
                .unwrap();
        }
        b.finish(meta('C')).unwrap().0
    }

    fn naive(ix: &VolumeIndex, q: &str) -> Vec<u32> {
        let q = text::fold_str(q);
        (1..ix.len() as u32)
            .filter(|&i| memmem::find(ix.folded_name(i), q.as_bytes()).is_some())
            .collect()
    }

    #[test]
    fn basic_case_insensitive() {
        let ix = build(&["Readme.MD", "main.rs", "README.txt", "other"]);
        assert_eq!(find_substring(&ix, "readme", None), vec![1, 3]);
        assert_eq!(find_substring(&ix, "ME.", None), vec![1, 3]);
        assert_eq!(find_substring(&ix, "zzz", None), Vec::<u32>::new());
    }

    #[test]
    fn one_hit_per_entry_and_no_cross_name_matches() {
        let ix = build(&["aaaa", "ab", "ba"]);
        assert_eq!(find_substring(&ix, "a", None), vec![1, 2, 3]);
        // "ab" + "ba" are adjacent in the arena but separated by NUL.
        assert_eq!(find_substring(&ix, "bb", None), Vec::<u32>::new());
    }

    #[test]
    fn matches_naive_on_many_names_across_chunks() {
        let names: Vec<String> = (0..60_000)
            .map(|i| format!("File_{i:05}_{}.txt", i % 97))
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let ix = build(&refs);
        for q in ["file_0", "_42.", "9_1", "TXT", "e_59999"] {
            assert_eq!(find_substring(&ix, q, None), naive(&ix, q), "query {q}");
        }
    }

    #[test]
    fn empty_query_returns_all_but_root() {
        let ix = build(&["a", "b"]);
        assert_eq!(find_substring(&ix, "", None), vec![1, 2]);
    }

    #[test]
    fn cancel_returns_early() {
        let ix = build(&["a", "b"]);
        let c = AtomicBool::new(true);
        assert!(find_substring(&ix, "a", Some(&c)).is_empty());
    }

    #[test]
    fn sort_and_limit() {
        let ix = build(&["c", "B", "a", "d"]);
        let mut ids = find_substring(&ix, "", None);
        sort_by_name(&ix, &mut ids, Some(2));
        assert_eq!(ids, vec![3, 2]);
    }
}
