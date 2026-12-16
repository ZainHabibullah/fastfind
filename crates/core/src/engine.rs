//! Query execution over one or more volume indexes. SPEC.md §7.
//!
//! Per volume: choose a *driver* literal that every match must contain
//! (longest positive name literal in the top-level AND), scan the folded
//! arena for it with memmem, and check the full query on each candidate.
//! Queries without such a literal check every entry in parallel chunks.
//! Fuzzy mode scores every name with nucleo-matcher and ranks by score.

use std::cmp::Ordering;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, Weak};

use memchr::memmem;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use rayon::prelude::*;

use crate::delta::Delta;
use crate::index::{VolumeIndex, NONE, ROOT};
use crate::query::{Mode, Node, Query, Term};
use crate::search::find_literal;
use crate::snapshot::Snapshot;

/// Entries per parallel chunk in full scans (cancellation granularity).
const SCAN_CHUNK: u32 = 16 * 1024;

/// Result order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    /// Case-insensitive name, using the presorted name rank.
    #[default]
    Name,
    /// Full path, component by component.
    Path,
}

#[derive(Clone, Debug, Default)]
pub struct SearchOptions<'a> {
    pub sort: Sort,
    /// Keep at most this many hits (all are still counted in `total`).
    pub limit: Option<usize>,
    /// Set by the caller (e.g. on a new keystroke) to stop the search early.
    pub cancel: Option<&'a AtomicBool>,
}

/// One result: entry `idx` of snapshot `volumes[volume]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    pub volume: usize,
    pub idx: u32,
    /// Fuzzy score (higher is better); 0 in other modes.
    pub score: u32,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResult {
    /// Sorted hits, at most `limit`.
    pub hits: Vec<Hit>,
    /// Total number of matches before the limit.
    pub total: usize,
    /// True if the search was cancelled; `hits` is then empty.
    pub cancelled: bool,
}

/// Per-volume state prepared for one query.
struct Prepared<'a> {
    snap: &'a Snapshot,
    ix: &'a VolumeIndex,
    delta: Option<&'a Delta>,
    /// For each path term id: does each folder's path contain the needle?
    /// Indexed by entry id (up to the snapshot's id bound).
    path_dirs: Vec<Vec<bool>>,
    /// For each path term id: does the orphan prefix contain the needle?
    path_orphan: Vec<bool>,
}

fn collect_path_terms<'q>(n: &'q Node, out: &mut Vec<&'q Term>) {
    match n {
        Node::And(v) | Node::Or(v) => v.iter().for_each(|c| collect_path_terms(c, out)),
        Node::Not(c) => collect_path_terms(c, out),
        Node::Term(t @ Term::Path { .. }) => out.push(t),
        Node::Term(_) | Node::All => {}
    }
}

impl<'a> Prepared<'a> {
    fn new(snap: &'a Snapshot, q: &Query) -> Self {
        let ix = &**snap.base();
        let delta = snap.delta_if_any();
        if q.path_terms == 0 {
            return Prepared {
                snap,
                ix,
                delta,
                path_dirs: Vec::new(),
                path_orphan: Vec::new(),
            };
        }
        let paths = ix.dir_paths();
        let mut terms = Vec::new();
        collect_path_terms(&q.root, &mut terms);
        let mut path_dirs = vec![Vec::new(); q.path_terms];
        let mut path_orphan = vec![false; q.path_terms];
        let entries = ix.entries();
        let bound = snap.id_bound() as usize;
        for t in terms {
            if let Term::Path { needle, id } = t {
                let f = memmem::Finder::new(needle);
                let mut bits: Vec<bool> = (0..ix.len() as u32)
                    .into_par_iter()
                    .with_min_len(4096)
                    .map(|i| {
                        (i == ROOT || entries[i as usize].is_dir())
                            && f.find(paths.dir(i)).is_some()
                    })
                    .collect();
                bits.resize(bound.max(bits.len()), false);
                // Folders whose path changed since the base.
                for (g, p) in snap.changed_dirs() {
                    if let Some(b) = bits.get_mut(g as usize) {
                        *b = f.find(p).is_some();
                    }
                }
                path_dirs[*id] = bits;
                path_orphan[*id] = f.find(paths.orphan_prefix()).is_some();
            }
        }
        Prepared {
            snap,
            ix,
            delta,
            path_dirs,
            path_orphan,
        }
    }

    /// True if base entry `i` still holds current data.
    #[inline]
    fn base_live(&self, i: u32) -> bool {
        self.delta.is_none_or(|d| !d.is_stale(i))
    }

    #[inline]
    fn name(&self, i: u32) -> &'a [u8] {
        match self.delta {
            None => self.ix.name(i),
            Some(_) => self.snap.name(i),
        }
    }

    #[inline]
    fn folded(&self, i: u32) -> &'a [u8] {
        match self.delta {
            None => self.ix.folded_name(i),
            Some(_) => self.snap.folded_name(i),
        }
    }

    #[inline]
    fn is_dir(&self, i: u32) -> bool {
        match self.delta {
            None => self.ix.entry(i).is_dir(),
            Some(_) => self.snap.flags(i) & crate::index::flags::DIR != 0,
        }
    }

    #[inline]
    fn parent(&self, i: u32) -> u32 {
        match self.delta {
            None => self.ix.entry(i).parent,
            Some(_) => self.snap.parent(i),
        }
    }

    fn eval(&self, n: &Node, i: u32) -> bool {
        match n {
            Node::All => true,
            Node::And(v) => v.iter().all(|c| self.eval(c, i)),
            Node::Or(v) => v.iter().any(|c| self.eval(c, i)),
            Node::Not(c) => !self.eval(c, i),
            Node::Term(t) => self.term(t, i),
        }
    }

    fn term(&self, t: &Term, i: u32) -> bool {
        match t {
            Term::Substring {
                needle,
                case_sensitive,
            } => {
                let hay = if *case_sensitive {
                    self.name(i)
                } else {
                    self.folded(i)
                };
                memmem::find(hay, needle).is_some()
            }
            Term::WholeWord {
                needle,
                case_sensitive,
            } => {
                let hay = if *case_sensitive {
                    self.name(i)
                } else {
                    self.folded(i)
                };
                whole_word(hay, needle)
            }
            Term::Glob {
                glob,
                case_sensitive,
            } => glob.is_match(if *case_sensitive {
                self.name(i)
            } else {
                self.folded(i)
            }),
            Term::Regex { re, .. } => re.is_match(self.name(i)),
            Term::Ext(exts) => {
                if self.is_dir(i) {
                    return false;
                }
                let name = self.folded(i);
                match memchr::memrchr(b'.', name) {
                    Some(dot) => exts.iter().any(|e| &name[dot + 1..] == e.as_slice()),
                    None => false,
                }
            }
            Term::IsDir(d) => self.is_dir(i) == *d,
            Term::Drive(ds) => ds.contains(&self.ix.meta().drive),
            Term::Path { needle, id } => self.path(needle, *id, i),
        }
    }

    fn path(&self, needle: &[u8], id: usize, i: u32) -> bool {
        let Some(dirs) = self.path_dirs.get(id) else {
            return false;
        };
        let bit = |g: u32| dirs.get(g as usize).copied().unwrap_or(false);
        let (is_dir, parent) = match self.delta {
            None => {
                let e = self.ix.entry(i);
                (e.is_dir(), e.parent)
            }
            Some(_) => (self.is_dir(i), self.parent(i)),
        };
        if is_dir {
            return bit(i);
        }
        let parent_match = if parent == NONE {
            self.path_orphan[id]
        } else {
            bit(parent)
        };
        if parent_match {
            return true;
        }
        let name = self.folded(i);
        match memchr::memrchr(b'\\', needle) {
            // Entirely inside the name.
            None => memmem::find(name, needle).is_some(),
            // Crossing the last separator: "...dir\name-prefix".
            Some(k) => {
                self.snap.dir_path(parent).ends_with(&needle[..k])
                    && name.starts_with(&needle[k + 1..])
            }
        }
    }
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

fn whole_word(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    memmem::find_iter(hay, needle).any(|pos| {
        let end = pos + needle.len();
        (pos == 0 || !is_word_byte(hay[pos - 1])) && (end == hay.len() || !is_word_byte(hay[end]))
    })
}

/// Which part of the query a driver hit already satisfies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Implied {
    Nothing,
    Root,
    /// The top-level AND child with this index.
    Child(usize),
}

/// Folded literals to scan for: every match contains at least one.
#[derive(Debug)]
struct Driver {
    lits: Vec<Vec<u8>>,
    implied: Implied,
}

/// Literals for one node and whether finding them implies the node matches.
fn node_literals(n: &Node) -> Option<(Vec<Vec<u8>>, bool)> {
    match n {
        Node::Term(t) => t.name_literals().map(|l| (l, t.implied_by_literal())),
        Node::Or(children) => {
            let mut lits = Vec::new();
            let mut implied = true;
            for c in children {
                let (l, imp) = match c {
                    Node::Term(_) | Node::Or(_) => node_literals(c)?,
                    _ => return None,
                };
                lits.extend(l);
                implied &= imp;
            }
            Some((lits, implied))
        }
        Node::And(items) => items
            .iter()
            .filter_map(node_literals)
            .max_by_key(|(l, _)| score(l))
            .map(|(l, _)| (l, false)),
        _ => None,
    }
}

/// Selectivity heuristic: longer literals and fewer alternatives are better.
fn score(lits: &[Vec<u8>]) -> usize {
    let min = lits.iter().map(Vec::len).min().unwrap_or(0);
    min * 4 / lits.len().clamp(1, 4)
}

fn driver(root: &Node) -> Option<Driver> {
    let d = match root {
        Node::And(items) => items
            .iter()
            .enumerate()
            .filter_map(|(k, n)| node_literals(n).map(|(l, imp)| (k, l, imp)))
            .max_by_key(|(_, l, _)| score(l))
            .map(|(k, lits, imp)| Driver {
                lits,
                implied: if imp {
                    Implied::Child(k)
                } else {
                    Implied::Nothing
                },
            }),
        other => node_literals(other).map(|(lits, imp)| Driver {
            lits,
            implied: if imp { Implied::Root } else { Implied::Nothing },
        }),
    }?;
    (!d.lits.is_empty() && d.lits.iter().all(|l| !l.is_empty())).then_some(d)
}

fn cancelled(c: Option<&AtomicBool>) -> bool {
    c.is_some_and(|c| c.load(AtomicOrdering::Relaxed))
}

/// Matching entries of one volume (base entries in index order, then changed
/// and new entries), or `None` if cancelled.
fn match_volume(p: &Prepared<'_>, q: &Query, cancel: Option<&AtomicBool>) -> Option<Vec<u32>> {
    let root = &q.root;
    let mut out = match driver(root) {
        Some(d) => {
            let accept = |i: u32| {
                p.base_live(i)
                    && match (d.implied, root) {
                        (Implied::Root, _) => true,
                        (Implied::Child(k), Node::And(items)) => items
                            .iter()
                            .enumerate()
                            .all(|(j, c)| j == k || p.eval(c, i)),
                        _ => p.eval(root, i),
                    }
            };
            if let [lit] = d.lits.as_slice() {
                find_literal(p.ix, lit, cancel, accept)?
            } else {
                let mut all = Vec::new();
                for lit in &d.lits {
                    all.extend(find_literal(p.ix, lit, cancel, accept)?);
                }
                all.par_sort_unstable();
                all.dedup();
                all
            }
        }
        None => {
            let n = p.ix.len() as u32;
            let chunks: Vec<u32> = (1..n).step_by(SCAN_CHUNK as usize).collect();
            let v: Vec<u32> = chunks
                .into_par_iter()
                .map(|start| {
                    if cancelled(cancel) {
                        return Vec::new();
                    }
                    let end = start.saturating_add(SCAN_CHUNK).min(n);
                    match p.delta {
                        None => (start..end).filter(|&i| p.eval(root, i)).collect(),
                        Some(_) => (start..end)
                            .filter(|&i| p.base_live(i) && p.eval(root, i))
                            .collect::<Vec<u32>>(),
                    }
                })
                .flatten_iter()
                .collect();
            if cancelled(cancel) {
                return None;
            }
            v
        }
    };
    // Changed and new entries are few: check the whole query on each.
    if let Some(d) = p.delta {
        out.extend(d.live().map(|it| it.id).filter(|&g| p.eval(root, g)));
    }
    Some(out)
}

/// Fuzzy-scores every name of one volume. Returns (id, score) pairs.
fn fuzzy_volume(
    snap: &Snapshot,
    pattern: &Pattern,
    cancel: Option<&AtomicBool>,
) -> Option<Vec<(u32, u32)>> {
    let ix = &**snap.base();
    let delta = snap.delta_if_any();
    let n = ix.len() as u32;
    let score = |matcher: &mut Matcher, buf: &mut Vec<char>, name: &[u8]| {
        let name = crate::text::display(name);
        pattern.score(Utf32Str::new(&name, buf), matcher)
    };
    let chunks: Vec<u32> = (1..n).step_by(SCAN_CHUNK as usize).collect();
    let mut v: Vec<(u32, u32)> = chunks
        .into_par_iter()
        .map(|start| {
            let mut out = Vec::new();
            if cancelled(cancel) {
                return out;
            }
            let mut matcher = Matcher::new(Config::DEFAULT);
            let mut buf = Vec::new();
            let end = start.saturating_add(SCAN_CHUNK).min(n);
            for i in start..end {
                if delta.is_some_and(|d| d.is_stale(i)) {
                    continue;
                }
                if let Some(s) = score(&mut matcher, &mut buf, ix.name(i)) {
                    out.push((i, s));
                }
            }
            out
        })
        .flatten_iter()
        .collect();
    if cancelled(cancel) {
        return None;
    }
    if let Some(d) = delta {
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut buf = Vec::new();
        for it in d.live() {
            if let Some(s) = score(&mut matcher, &mut buf, d.item_name(it)) {
                v.push((it.id, s));
            }
        }
    }
    Some(v)
}

/// Keeps the `limit` smallest elements of `v` under `cmp`, sorted.
fn top_k<T, F>(v: &mut Vec<T>, limit: Option<usize>, cmp: F)
where
    T: Send,
    F: Fn(&T, &T) -> Ordering + Sync,
{
    if let Some(l) = limit {
        if l == 0 {
            v.clear();
            return;
        }
        if l < v.len() {
            v.select_nth_unstable_by(l - 1, &cmp);
            v.truncate(l);
        }
    }
    v.par_sort_unstable_by(cmp);
}

/// Runs `q` over `volumes` and returns sorted hits.
pub fn search(volumes: &[&Snapshot], q: &Query, opts: &SearchOptions<'_>) -> SearchResult {
    let cancel = opts.cancel;
    let mut total = 0usize;
    let mut hits: Vec<Hit> = Vec::new();

    if q.mode == Mode::Fuzzy {
        let Some(text) = q.fuzzy.as_deref() else {
            return search(
                volumes,
                &Query {
                    mode: Mode::Substring,
                    ..q.clone()
                },
                opts,
            );
        };
        let pattern = Pattern::parse(text, CaseMatching::Smart, Normalization::Smart);
        for (v, snap) in volumes.iter().enumerate() {
            let Some(mut scored) = fuzzy_volume(snap, &pattern, cancel) else {
                return SearchResult {
                    cancelled: true,
                    ..Default::default()
                };
            };
            total += scored.len();
            top_k(&mut scored, opts.limit, |a, b| {
                b.1.cmp(&a.1)
                    .then(snap.name_key(a.0).cmp(&snap.name_key(b.0)))
            });
            hits.extend(scored.into_iter().map(|(idx, score)| Hit {
                volume: v,
                idx,
                score,
            }));
        }
        top_k(&mut hits, opts.limit, |a, b| {
            b.score.cmp(&a.score).then_with(|| cmp_name(volumes, a, b))
        });
        return SearchResult {
            hits,
            total,
            cancelled: false,
        };
    }

    // Per-volume sorted runs (already cut to the limit), merged below.
    let mut name_runs: Vec<(usize, Vec<u32>)> = Vec::new();
    let mut path_runs: Vec<(char, usize, Vec<u32>)> = Vec::new();
    for (v, snap) in volumes.iter().enumerate() {
        let prepared = Prepared::new(snap, q);
        let Some(mut ids) = match_volume(&prepared, q, cancel) else {
            return SearchResult {
                cancelled: true,
                ..Default::default()
            };
        };
        total += ids.len();
        match opts.sort {
            // Ordered after the loop, across all volumes at once.
            Sort::Name => name_runs.push((v, std::mem::take(&mut ids))),
            Sort::Path => {
                let drive = snap.meta().drive;
                let mut k: Vec<(u64, u64, u32)> = match snap.delta_if_any() {
                    // No changes: one packed key (folder rank, name rank).
                    None => {
                        let ix = &**snap.base();
                        let dp = ix.dir_paths();
                        ids.par_iter()
                            .map(|&idx| (dp.path_key(ix, idx), 0, idx))
                            .collect()
                    }
                    Some(_) => ids
                        .par_iter()
                        .map(|&idx| (snap.dir_key(snap.parent(idx)), snap.name_key(idx), idx))
                        .collect(),
                };
                top_k(&mut k, opts.limit, |a, b| (a.0, a.1).cmp(&(b.0, b.1)));
                path_runs.push((drive, v, k.into_iter().map(|(_, _, idx)| idx).collect()));
            }
        }
    }
    if cancelled(cancel) {
        return SearchResult {
            cancelled: true,
            ..Default::default()
        };
    }
    match opts.sort {
        Sort::Name => hits = order_by_name(volumes, &name_runs, opts.limit),
        Sort::Path => {
            // Paths start with the drive letter, so volumes sort as whole
            // blocks: concatenate in drive order.
            path_runs.sort_by_key(|(drive, v, _)| (*drive, *v));
            let n: usize = path_runs.iter().map(|r| r.2.len()).sum();
            hits.reserve(n.min(opts.limit.unwrap_or(usize::MAX)));
            'outer: for (_, v, ids) in &path_runs {
                for &idx in ids {
                    if opts.limit.is_some_and(|l| hits.len() >= l) {
                        break 'outer;
                    }
                    hits.push(Hit {
                        volume: *v,
                        idx,
                        score: 0,
                    });
                }
            }
        }
    }
    SearchResult {
        hits,
        total,
        cancelled: false,
    }
}

fn cmp_name(volumes: &[&Snapshot], a: &Hit, b: &Hit) -> Ordering {
    if a.volume == b.volume {
        let s = volumes[a.volume];
        return s.name_key(a.idx).cmp(&s.name_key(b.idx));
    }
    let (sa, sb) = (volumes[a.volume], volumes[b.volume]);
    (sa.folded_name(a.idx), sa.name(a.idx), a.volume).cmp(&(
        sb.folded_name(b.idx),
        sb.name(b.idx),
        b.volume,
    ))
}

/// Below this many matches a comparison sort is cheaper than the rank bitset.
const RANK_BITSET_MIN: usize = 4096;

/// The name order of all entries of a set of base indexes together: for
/// each volume `rank[v][idx]` is the entry's position in that order, and
/// `order[rank]` is the entry (`volume << 32 | idx`). With it, sorting any
/// number of matches by name needs no name comparisons.
struct GlobalOrder {
    bases: Vec<Weak<VolumeIndex>>,
    rank: Vec<Vec<u32>>,
    order: Vec<u64>,
}

/// The order for the last set of volumes searched. It is rebuilt when the
/// set changes (a compaction, another drive filter). The `Weak`s pin the
/// bases' addresses, so comparing them identifies the set without keeping
/// the indexes alive.
static GLOBAL_ORDER: Mutex<Option<Arc<GlobalOrder>>> = Mutex::new(None);

fn global_order(volumes: &[&Snapshot]) -> Arc<GlobalOrder> {
    let mut slot = GLOBAL_ORDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(g) = slot.as_ref() {
        let same = g.bases.len() == volumes.len()
            && g.bases
                .iter()
                .zip(volumes)
                .all(|(w, s)| std::ptr::eq(w.as_ptr(), Arc::as_ptr(s.base())));
        if same {
            return Arc::clone(g);
        }
    }
    // Merge the volumes' own name orders once, comparing base names only.
    let plain: Vec<Snapshot> = volumes
        .iter()
        .map(|s| Snapshot::new(Arc::clone(s.base())))
        .collect();
    let refs: Vec<&Snapshot> = plain.iter().collect();
    let runs: Vec<(usize, Vec<u32>)> = refs
        .iter()
        .enumerate()
        .map(|(v, s)| (v, s.base().name_order().to_vec()))
        .collect();
    let merged = merge_by_name(&refs, &runs, None);
    let mut rank: Vec<Vec<u32>> = refs.iter().map(|s| vec![0; s.base().len()]).collect();
    let mut order = Vec::with_capacity(merged.len());
    for (r, h) in merged.iter().enumerate() {
        rank[h.volume][h.idx as usize] = r as u32;
        order.push(((h.volume as u64) << 32) | u64::from(h.idx));
    }
    let g = Arc::new(GlobalOrder {
        bases: volumes.iter().map(|s| Arc::downgrade(s.base())).collect(),
        rank,
        order,
    });
    *slot = Some(Arc::clone(&g));
    g
}

/// Sorts the matches of all volumes by name, keeping the first `limit`.
///
/// Small results are sorted by comparing names. Large ones (a one-letter
/// query matches most of every volume) are not compared at all: every
/// unchanged entry has a rank in the name order (its volume's own, or the
/// cached [`GlobalOrder`] for several volumes), so each match sets bit
/// `rank` in a bitset, and reading the set bits in order yields the matches
/// sorted, in linear time. Entries changed since the bases were built are
/// few; they are sorted by name and placed by binary search.
fn order_by_name(
    volumes: &[&Snapshot],
    per_volume: &[(usize, Vec<u32>)],
    limit: Option<usize>,
) -> Vec<Hit> {
    let total: usize = per_volume.iter().map(|r| r.1.len()).sum();
    let want = limit.map_or(total, |l| l.min(total));
    if want == 0 {
        return Vec::new();
    }
    if total < RANK_BITSET_MIN {
        let mut hits: Vec<Hit> = per_volume
            .iter()
            .flat_map(|(v, ids)| ids.iter().map(move |&i| hit(*v, i)))
            .collect();
        top_k(&mut hits, limit, |a, b| cmp_name(volumes, a, b));
        return hits;
    }
    // One volume: its own rank and order. Several: the global order.
    let single = match volumes {
        [s] => Some(&**s.base()),
        _ => None,
    };
    let global = single.is_none().then(|| global_order(volumes));
    let entries = match (&single, &global) {
        (Some(ix), _) => ix.len(),
        (None, Some(g)) => g.order.len(),
        (None, None) => 0,
    };
    // One thread sets the bits: the bitset is small (it fits in L2), and the
    // ranks are read in index order.
    let mut bits = vec![0u64; entries.div_ceil(64)];
    let mut changed: Vec<Hit> = Vec::new();
    for (v, ids) in per_volume {
        let delta = volumes[*v].delta_if_any();
        let ranks: &[u32] = match (&single, &global) {
            (Some(ix), _) => &ix.name_rank,
            (None, Some(g)) => &g.rank[*v],
            (None, None) => &[],
        };
        for &i in ids {
            match ranks.get(i as usize) {
                Some(&r) if delta.is_none_or(|d| !d.changed(i)) => {
                    bits[(r >> 6) as usize] |= 1 << (r & 63);
                }
                _ => changed.push(hit(*v, i)),
            }
        }
    }
    let base_total = total - changed.len();
    let base_want = want.min(base_total);
    let entry_at = |r: usize| match (&single, &global) {
        (Some(ix), _) => hit(0, ix.name_order()[r]),
        (None, Some(g)) => hit((g.order[r] >> 32) as usize, g.order[r] as u32),
        (None, None) => hit(0, 0),
    };
    // Ranks of the set bits of one word, ascending.
    let ranks_of = |word_index: usize, mut w: u64| {
        std::iter::from_fn(move || {
            (w != 0).then(|| {
                let bit = w.trailing_zeros() as usize;
                w &= w - 1;
                word_index * 64 + bit
            })
        })
    };
    const WORDS: usize = 512;
    let base: Vec<Hit> = if base_want < base_total {
        // A limit: read only as far as needed.
        bits.iter()
            .enumerate()
            .flat_map(|(wi, &w)| ranks_of(wi, w))
            .map(entry_at)
            .take(base_want)
            .collect()
    } else {
        bits.par_chunks(WORDS)
            .enumerate()
            .flat_map_iter(|(c, words)| {
                words
                    .iter()
                    .enumerate()
                    .flat_map(move |(k, &w)| ranks_of(c * WORDS + k, w))
            })
            .map(entry_at)
            .collect()
    };
    if changed.is_empty() {
        return base;
    }
    // Place the few changed entries among the base hits.
    changed.par_sort_unstable_by(|a, b| cmp_name(volumes, a, b));
    let at: Vec<usize> = changed
        .par_iter()
        .map(|c| base.partition_point(|b| cmp_name(volumes, b, c) == Ordering::Less))
        .collect();
    let mut out = Vec::with_capacity(want);
    let mut taken = 0;
    for (c, &p) in changed.iter().zip(&at) {
        let upto = p.max(taken).min(taken + (want - out.len()));
        out.extend_from_slice(&base[taken..upto]);
        taken = upto;
        if out.len() >= want {
            break;
        }
        out.push(*c);
    }
    let room = (want - out.len()).min(base.len() - taken);
    out.extend_from_slice(&base[taken..taken + room]);
    out
}

/// Merges per-volume runs, each already sorted by name, into one
/// name-sorted list of at most `limit` hits.
fn merge_by_name(
    volumes: &[&Snapshot],
    runs: &[(usize, Vec<u32>)],
    limit: Option<usize>,
) -> Vec<Hit> {
    let runs: Vec<(usize, &[u32])> = runs
        .iter()
        .filter(|(_, r)| !r.is_empty())
        .map(|(v, r)| (*v, r.as_slice()))
        .collect();
    let total: usize = runs.iter().map(|r| r.1.len()).sum();
    let want = limit.map_or(total, |l| l.min(total));
    let Some(&(lv, longest)) = runs.iter().max_by_key(|r| r.1.len()) else {
        return Vec::new();
    };
    if runs.len() == 1 {
        return longest[..want].iter().map(|&i| hit(lv, i)).collect();
    }
    // Small outputs: one sequential merge that stops at `want`.
    if want < PARALLEL_MERGE_MIN {
        let mut out = Vec::with_capacity(want);
        merge_into(volumes, &runs, want, &mut out);
        return out;
    }
    // Large outputs: cut the key space at evenly spaced elements of the
    // longest run, cut every run at the same keys by binary search, and
    // merge the segments in parallel.
    let parts = (rayon::current_num_threads() * 4).clamp(2, 256);
    let mut cuts: Vec<Vec<usize>> = (1..parts)
        .into_par_iter()
        .map(|j| {
            let pivot = hit(lv, longest[j * longest.len() / parts]);
            runs.iter()
                .map(|&(v, r)| {
                    r.partition_point(|&x| cmp_name(volumes, &hit(v, x), &pivot) == Ordering::Less)
                })
                .collect()
        })
        .collect();
    cuts.insert(0, vec![0; runs.len()]);
    cuts.push(runs.iter().map(|r| r.1.len()).collect());
    let segments: Vec<Vec<Hit>> = cuts
        .par_windows(2)
        .map(|w| {
            let seg: Vec<(usize, &[u32])> = runs
                .iter()
                .enumerate()
                .map(|(k, &(v, r))| (v, &r[w[0][k]..w[1][k]]))
                .collect();
            let n = seg.iter().map(|s| s.1.len()).sum();
            let mut out = Vec::with_capacity(n);
            merge_into(volumes, &seg, n, &mut out);
            out
        })
        .collect();
    let mut out = Vec::with_capacity(want);
    for s in segments {
        let room = want - out.len();
        out.extend(s.into_iter().take(room));
        if out.len() == want {
            break;
        }
    }
    out
}

/// Below this many output hits the merge runs on one thread.
const PARALLEL_MERGE_MIN: usize = 50_000;

fn hit(volume: usize, idx: u32) -> Hit {
    Hit {
        volume,
        idx,
        score: 0,
    }
}

/// k-way merge of name-sorted runs into `out`, stopping at `want` hits.
/// After picking the smallest head it keeps copying from that run while it
/// stays below the runner-up's head, so long one-volume stretches cost one
/// comparison per hit.
fn merge_into(volumes: &[&Snapshot], runs: &[(usize, &[u32])], want: usize, out: &mut Vec<Hit>) {
    let mut pos = vec![0usize; runs.len()];
    let head = |k: usize, pos: &[usize]| hit(runs[k].0, runs[k].1[pos[k]]);
    while out.len() < want {
        let mut best: Option<usize> = None;
        let mut second: Option<usize> = None;
        for k in 0..runs.len() {
            if pos[k] >= runs[k].1.len() {
                continue;
            }
            match best {
                None => best = Some(k),
                Some(b) if cmp_name(volumes, &head(k, &pos), &head(b, &pos)) == Ordering::Less => {
                    second = best;
                    best = Some(k);
                }
                Some(_) => match second {
                    Some(s)
                        if cmp_name(volumes, &head(k, &pos), &head(s, &pos)) != Ordering::Less => {}
                    _ => second = Some(k),
                },
            }
        }
        let Some(b) = best else {
            break;
        };
        let Some(s) = second else {
            let take = (runs[b].1.len() - pos[b]).min(want - out.len());
            out.extend(
                runs[b].1[pos[b]..pos[b] + take]
                    .iter()
                    .map(|&i| hit(runs[b].0, i)),
            );
            break;
        };
        let rival = head(s, &pos);
        loop {
            out.push(head(b, &pos));
            pos[b] += 1;
            if out.len() >= want
                || pos[b] >= runs[b].1.len()
                || cmp_name(volumes, &head(b, &pos), &rival) != Ordering::Less
            {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::tests::{id, meta};
    use crate::builder::IndexBuilder;
    use crate::flags;

    const ROOT_ID: u64 = 5 | (5 << 48);

    /// Builds an index from (path, is_dir) where paths use `\` and parents
    /// come before children.
    fn build(drive: char, items: &[(&str, bool)]) -> Snapshot {
        let mut b = IndexBuilder::new(ROOT_ID);
        let mut ids: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        for (k, (path, dir)) in items.iter().enumerate() {
            let rec = id(100 + k as u64, 1);
            let (parent, name) = match path.rfind('\\') {
                Some(p) => (ids[&path[..p]], &path[p + 1..]),
                None => (ROOT_ID, *path),
            };
            ids.insert(path.to_string(), rec);
            b.push(
                rec,
                parent,
                name.encode_utf16(),
                if *dir { flags::DIR } else { 0 },
            )
            .unwrap();
        }
        Snapshot::from(b.finish(meta(drive)).unwrap().0)
    }

    fn sample() -> Snapshot {
        build(
            'C',
            &[
                ("Users", true),
                ("Users\\alex", true),
                ("Users\\alex\\Documents", true),
                ("Users\\alex\\Documents\\Report 2024.docx", false),
                ("Users\\alex\\Documents\\report_final.PDF", false),
                ("Users\\alex\\main.rs", false),
                ("Users\\alex\\lib.rs", false),
                ("Users\\alex\\notes.txt", false),
                ("Program Files", true),
                ("Program Files\\App", true),
                ("Program Files\\App\\app.exe", false),
                ("Program Files\\App\\readme.md", false),
                ("Windows", true),
                ("Windows\\notepad.exe", false),
                ("Windows\\System32", true),
                ("Windows\\System32\\kernel32.dll", false),
                ("mainframe.txt", false),
            ],
        )
    }

    fn run(ix: &Snapshot, q: &str, mode: Mode) -> Vec<String> {
        let q = Query::parse(q, mode, false).unwrap();
        let r = search(&[ix], &q, &SearchOptions::default());
        assert_eq!(r.total, r.hits.len());
        r.hits.iter().map(|h| ix.path(h.idx)).collect()
    }

    fn names(ix: &Snapshot, q: &str) -> Vec<String> {
        let mut v: Vec<String> = run(ix, q, Mode::Substring)
            .into_iter()
            .map(|p| p.rsplit('\\').next().unwrap_or("").to_string())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn substring_and_or_not() {
        let ix = sample();
        assert_eq!(
            names(&ix, "report"),
            ["Report 2024.docx", "report_final.PDF"]
        );
        assert_eq!(names(&ix, "report pdf"), ["report_final.PDF"]);
        assert_eq!(names(&ix, "report !pdf"), ["Report 2024.docx"]);
        assert_eq!(
            names(&ix, "main | notepad"),
            ["main.rs", "mainframe.txt", "notepad.exe"]
        );
        assert_eq!(names(&ix, "app .exe|.md"), ["app.exe"]);
        assert_eq!(names(&ix, "(.rs | .md) app"), Vec::<String>::new());
        assert_eq!(names(&ix, "\"report 2024\""), ["Report 2024.docx"]);
    }

    #[test]
    fn whole_word_mode_and_modifier() {
        let ix = sample();
        assert_eq!(names(&ix, "ww:main"), ["main.rs"]);
        let v: Vec<String> = run(&ix, "main", Mode::WholeWord);
        assert_eq!(v, ["C:\\Users\\alex\\main.rs"]);
        // '_' separates words.
        assert_eq!(names(&ix, "ww:final"), ["report_final.PDF"]);
    }

    #[test]
    fn globs() {
        let ix = sample();
        assert_eq!(names(&ix, "*.rs"), ["lib.rs", "main.rs"]);
        assert_eq!(names(&ix, "main*"), ["main.rs", "mainframe.txt"]);
        assert_eq!(names(&ix, "?ib.rs"), ["lib.rs"]);
        let v: Vec<String> = run(&ix, "*.EXE", Mode::Glob);
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn regex_mode_and_modifier() {
        let ix = sample();
        let v = run(&ix, r"^(main|lib)\.rs$", Mode::Regex);
        assert_eq!(v.len(), 2);
        assert_eq!(names(&ix, r"regex:\d{4}"), ["Report 2024.docx"]);
        assert!(Query::parse("(", Mode::Regex, false).is_err());
    }

    #[test]
    fn ext_folder_file_drive_case() {
        let ix = sample();
        assert_eq!(names(&ix, "ext:rs;md"), ["lib.rs", "main.rs", "readme.md"]);
        assert_eq!(names(&ix, "ext:pdf"), ["report_final.PDF"]);
        assert_eq!(names(&ix, "folder:app"), ["App"]);
        assert_eq!(names(&ix, "file:app"), ["app.exe"]);
        assert_eq!(names(&ix, "folder:").len(), 7);
        assert_eq!(names(&ix, "drive:d"), Vec::<String>::new());
        assert_eq!(names(&ix, "drive:c ext:dll"), ["kernel32.dll"]);
        assert_eq!(names(&ix, "case:Report"), ["Report 2024.docx"]);
        assert_eq!(names(&ix, "case:PDF"), ["report_final.PDF"]);
        assert_eq!(names(&ix, "case:pdf"), Vec::<String>::new());
    }

    #[test]
    fn path_terms() {
        let ix = sample();
        assert_eq!(names(&ix, "path:alex ext:rs"), ["lib.rs", "main.rs"]);
        assert_eq!(
            names(&ix, "alex\\doc"),
            ["Documents", "Report 2024.docx", "report_final.PDF"]
        );
        // Crossing the last separator into the name.
        assert_eq!(names(&ix, "system32\\kern"), ["kernel32.dll"]);
        assert_eq!(names(&ix, "path:\"program files\\app\\r\""), ["readme.md"]);
        assert_eq!(
            names(&ix, "c:\\windows\\"),
            ["System32", "kernel32.dll", "notepad.exe"]
        );
        assert_eq!(
            names(&ix, "!path:users file:"),
            [
                "app.exe",
                "kernel32.dll",
                "mainframe.txt",
                "notepad.exe",
                "readme.md"
            ]
        );
    }

    #[test]
    fn sorting_and_limit() {
        let ix = sample();
        let q = Query::parse("ext:rs | ext:exe", Mode::Substring, false).unwrap();
        let r = search(
            &[&ix],
            &q,
            &SearchOptions {
                limit: Some(2),
                ..Default::default()
            },
        );
        assert_eq!(r.total, 4);
        let v: Vec<String> = r.hits.iter().map(|h| ix.path(h.idx)).collect();
        assert_eq!(
            v,
            ["C:\\Program Files\\App\\app.exe", "C:\\Users\\alex\\lib.rs"]
        );
        let r = search(
            &[&ix],
            &q,
            &SearchOptions {
                sort: Sort::Path,
                ..Default::default()
            },
        );
        let v: Vec<String> = r.hits.iter().map(|h| ix.path(h.idx)).collect();
        assert_eq!(
            v,
            [
                "C:\\Program Files\\App\\app.exe",
                "C:\\Users\\alex\\lib.rs",
                "C:\\Users\\alex\\main.rs",
                "C:\\Windows\\notepad.exe"
            ]
        );
    }

    #[test]
    fn multiple_volumes_merge() {
        let c = build('C', &[("alpha.txt", false), ("gamma.txt", false)]);
        let d = build('D', &[("beta.txt", false), ("Alpha.txt", false)]);
        let q = Query::parse("txt", Mode::Substring, false).unwrap();
        let r = search(&[&c, &d], &q, &SearchOptions::default());
        let v: Vec<String> = r
            .hits
            .iter()
            .map(|h| [&c, &d][h.volume].path(h.idx))
            .collect();
        assert_eq!(
            v,
            [
                "D:\\Alpha.txt",
                "C:\\alpha.txt",
                "D:\\beta.txt",
                "C:\\gamma.txt"
            ]
        );
        let q = Query::parse("drive:d", Mode::Substring, false).unwrap();
        assert_eq!(search(&[&c, &d], &q, &SearchOptions::default()).total, 2);
    }

    #[test]
    fn large_multi_volume_merge_equals_full_sort() {
        let a = Snapshot::from(crate::synth::generate(120_000, 1).unwrap());
        let b = Snapshot::from(crate::synth::generate(90_000, 2).unwrap());
        let c = Snapshot::from(crate::synth::generate(3_000, 3).unwrap());
        let vols = [&a, &b, &c];
        for text in ["", "e", "report", "zzzz-no-match"] {
            let q = Query::parse(text, Mode::Substring, false).unwrap();
            let all = search(&vols, &q, &SearchOptions::default());
            let mut expect = all.hits.clone();
            expect.sort_by(|x, y| cmp_name(&vols, x, y));
            assert_eq!(all.hits, expect, "query {text:?}");
            assert_eq!(all.hits.len(), all.total);
            for limit in [0, 1, 1000, 60_000] {
                let opts = SearchOptions {
                    limit: Some(limit),
                    ..SearchOptions::default()
                };
                let r = search(&vols, &q, &opts);
                let n = limit.min(expect.len());
                assert_eq!(r.hits, expect[..n], "query {text:?} limit {limit}");
                assert_eq!(r.total, all.total);
            }
            // Path sort: volume blocks in (drive, volume) order, each sorted
            // as when searched alone.
            let opts = SearchOptions {
                sort: Sort::Path,
                ..SearchOptions::default()
            };
            let r = search(&vols, &q, &opts);
            let mut joined = Vec::new();
            for (v, s) in vols.iter().enumerate() {
                let one = search(&[s], &q, &opts);
                joined.extend(one.hits.into_iter().map(|h| Hit { volume: v, ..h }));
            }
            assert_eq!(r.hits, joined, "path sort {text:?}");
        }
    }

    /// A snapshot of a synthetic volume with renames, deletes and new files.
    fn changed_snapshot(entries: usize, seed: u64) -> Snapshot {
        use crate::delta::{ChangeBatch, Delta};
        let ix = crate::synth::generate(entries, seed).unwrap();
        let mut ids = vec![0u64; ix.len()];
        for (id, idx) in ix.file_ids() {
            ids[idx as usize] = id;
        }
        let mut batch = ChangeBatch::new();
        let mut max_rec = 0;
        for i in 1..ix.len() as u32 {
            let e = ix.entry(i);
            max_rec = max_rec.max(ids[i as usize] & 0xFFFF_FFFF_FFFF);
            let parent = ids[e.parent as usize];
            if i % 7 == 0 {
                let name = format!("renamed e{i}.txt");
                batch.push_upsert(ids[i as usize], parent, name.encode_utf16(), e.flags);
            } else if i % 11 == 0 && !e.is_dir() {
                batch.push_delete(ids[i as usize]);
            }
        }
        for k in 0..500u64 {
            let name = format!("Ae new {k}.rs");
            batch.push_upsert(
                (max_rec + 1 + k) | (1 << 48),
                ids[0],
                name.encode_utf16(),
                0,
            );
        }
        let base = Arc::new(ix);
        let mut delta = Delta::new(&base);
        delta.apply(&base, &batch).unwrap();
        Snapshot::with_delta(base, Arc::new(delta), 1, None)
    }

    #[test]
    fn large_results_with_changes_are_complete_and_sorted() {
        let a = changed_snapshot(40_000, 7);
        let b = changed_snapshot(25_000, 8);
        for vols in [vec![&a], vec![&a, &b]] {
            for text in ["", "e", "a"] {
                let q = Query::parse(text, Mode::Substring, false).unwrap();
                let all = search(&vols, &q, &SearchOptions::default());
                // Complete: exactly the live entries whose name matches.
                let needle = text.as_bytes();
                let mut expect: Vec<(usize, u32)> = Vec::new();
                for (v, s) in vols.iter().enumerate() {
                    for i in 1..s.id_bound() {
                        let name = s.folded_name(i);
                        if s.contains(i)
                            && (needle.is_empty()
                                || name.windows(needle.len()).any(|w| w == needle))
                        {
                            expect.push((v, i));
                        }
                    }
                }
                let mut got: Vec<(usize, u32)> =
                    all.hits.iter().map(|h| (h.volume, h.idx)).collect();
                assert!(
                    got.len() >= RANK_BITSET_MIN,
                    "{text:?} must take the bitset path"
                );
                got.sort_unstable();
                assert_eq!(got, expect, "{text:?}: wrong set of hits");
                // Sorted: names never decrease (checked on the names themselves).
                let key = |h: &Hit| {
                    (
                        vols[h.volume].folded_name(h.idx),
                        vols[h.volume].name(h.idx),
                    )
                };
                assert!(
                    all.hits.windows(2).all(|w| key(&w[0]) <= key(&w[1])),
                    "{text:?}: not in name order"
                );
                // A limit returns the first hits of the same order.
                for limit in [1, 5_000, all.hits.len() + 10] {
                    let opts = SearchOptions {
                        limit: Some(limit),
                        ..SearchOptions::default()
                    };
                    let r = search(&vols, &q, &opts);
                    let n = limit.min(all.hits.len());
                    assert_eq!(r.hits, all.hits[..n], "{text:?} limit {limit}");
                }
            }
        }
    }

    #[test]
    fn fuzzy_ranks_best_first() {
        let ix = sample();
        let q = Query::parse("krnl32", Mode::Fuzzy, false).unwrap();
        let r = search(&[&ix], &q, &SearchOptions::default());
        assert_eq!(
            ix.path(r.hits[0].idx),
            "C:\\Windows\\System32\\kernel32.dll"
        );
        assert!(r.hits[0].score > 0);
        let q = Query::parse("rprtfnl", Mode::Fuzzy, false).unwrap();
        let r = search(&[&ix], &q, &SearchOptions::default());
        assert_eq!(r.total, 1);
    }

    #[test]
    fn cancelled_search_returns_flag() {
        let ix = sample();
        let flag = AtomicBool::new(true);
        for (q, m) in [
            ("report", Mode::Substring),
            ("ext:rs", Mode::Substring),
            ("x", Mode::Fuzzy),
        ] {
            let q = Query::parse(q, m, false).unwrap();
            let r = search(
                &[&ix],
                &q,
                &SearchOptions {
                    cancel: Some(&flag),
                    ..Default::default()
                },
            );
            assert!(r.cancelled);
            assert!(r.hits.is_empty());
        }
    }

    #[test]
    fn driver_scan_matches_full_scan() {
        // Compare driver-based results with a full evaluation on a larger index.
        let items: Vec<(String, bool)> = (0..20_000)
            .map(|i| {
                (
                    format!(
                        "dir{}\\File_{i}_{}.{}",
                        i % 50,
                        i % 7,
                        ["rs", "txt", "md"][i % 3]
                    ),
                    false,
                )
            })
            .collect();
        let mut all: Vec<(String, bool)> = (0..50).map(|d| (format!("dir{d}"), true)).collect();
        all.extend(items);
        let refs: Vec<(&str, bool)> = all.iter().map(|(s, d)| (s.as_str(), *d)).collect();
        let ix = build('C', &refs);
        for qs in [
            "file_1 ext:rs",
            "_3 | _4 !md",
            "*_5.txt",
            "ww:file",
            "dir7\\file_1",
            "_12 | _13",
            "file_1 (_3 | _4)",
            "regex:^file_1.*md$",
            "regex:\"(_42_|_43_)\"",
            "folder:dir1",
        ] {
            let q = Query::parse(qs, Mode::Substring, false).unwrap();
            let p = Prepared::new(&ix, &q);
            let fast = match_volume(&p, &q, None).unwrap();
            let slow: Vec<u32> = (1..ix.base().len() as u32)
                .filter(|&i| p.eval(&q.root, i))
                .collect();
            assert_eq!(fast, slow, "{qs}");
            assert!(!fast.is_empty(), "{qs}");
        }
    }
}
