//! Model test for live updates: random create / rename / move / delete /
//! attribute / record-reuse sequences are applied both to a simple model and
//! to base + delta. After every batch the snapshot must match the model, and
//! searches over it must equal searches over an index rebuilt from scratch.
//! Compaction and save/load are exercised along the way.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use fastfind_core::compact::compact;
use fastfind_core::{
    flags, persist, search, ChangeBatch, Delta, IndexBuilder, Mode, Query, ScanMethod,
    SearchOptions, Snapshot, Sort, VolumeIndex, VolumeMeta,
};

const ROOT_REC: u64 = 5;
const ROOT_SEQ: u16 = 5;

fn id(rec: u64, seq: u16) -> u64 {
    rec | (u64::from(seq) << 48)
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

#[derive(Clone, Debug)]
struct Node {
    seq: u16,
    parent: u64,
    name: String,
    dir: bool,
    hidden: bool,
}

#[derive(Default)]
struct Model {
    nodes: BTreeMap<u64, Node>,
    /// Last sequence number used per record (for reuse).
    seqs: BTreeMap<u64, u16>,
    next_rec: u64,
    counter: usize,
}

const WORDS: &[&str] = &[
    "Alpha", "beta", "Gamma", "delta", "Ünï", "report", "x y", "文件",
];
const EXTS: &[&str] = &["txt", "rs", "PDF", "md", ""];

impl Model {
    fn seq_of(&self, rec: u64) -> u16 {
        if rec == ROOT_REC {
            ROOT_SEQ
        } else {
            self.nodes[&rec].seq
        }
    }

    fn fresh_name(&mut self, rng: &mut Rng, dir: bool) -> String {
        self.counter += 1;
        let w = WORDS[rng.below(WORDS.len())];
        let e = EXTS[rng.below(EXTS.len())];
        if dir || e.is_empty() {
            format!("{w}_{}", self.counter)
        } else {
            format!("{w}_{}.{e}", self.counter)
        }
    }

    fn dirs(&self) -> Vec<u64> {
        std::iter::once(ROOT_REC)
            .chain(self.nodes.iter().filter(|(_, n)| n.dir).map(|(&r, _)| r))
            .collect()
    }

    fn is_ancestor(&self, anc: u64, mut rec: u64) -> bool {
        while rec != ROOT_REC {
            if rec == anc {
                return true;
            }
            rec = self.nodes[&rec].parent;
        }
        false
    }

    fn path(&self, mut rec: u64) -> String {
        let mut parts = Vec::new();
        while rec != ROOT_REC {
            let n = &self.nodes[&rec];
            parts.push(n.name.clone());
            rec = n.parent;
        }
        parts.reverse();
        format!("T:\\{}", parts.join("\\"))
    }

    fn paths(&self) -> BTreeSet<(String, bool)> {
        self.nodes
            .iter()
            .map(|(&r, n)| (self.path(r), n.dir))
            .collect()
    }

    fn entry_flags(n: &Node) -> u8 {
        (if n.dir { flags::DIR } else { 0 }) | (if n.hidden { flags::HIDDEN } else { 0 })
    }

    fn upsert(&self, rec: u64, out: &mut ChangeBatch) {
        let n = &self.nodes[&rec];
        out.push_upsert(
            id(rec, n.seq),
            id(n.parent, self.seq_of(n.parent)),
            n.name.encode_utf16(),
            Self::entry_flags(n),
        );
    }

    fn build(&self) -> VolumeIndex {
        let mut b = IndexBuilder::new(id(ROOT_REC, ROOT_SEQ));
        for (&rec, n) in &self.nodes {
            b.push(
                id(rec, n.seq),
                id(n.parent, self.seq_of(n.parent)),
                n.name.encode_utf16(),
                Self::entry_flags(n),
            )
            .unwrap();
        }
        b.finish(meta()).unwrap().0
    }

    /// Performs one random operation, recording its changes.
    fn step(&mut self, rng: &mut Rng, out: &mut ChangeBatch) {
        let recs: Vec<u64> = self.nodes.keys().copied().collect();
        match rng.below(10) {
            0..=2 => {
                // Create, sometimes reusing a freed record with a new sequence.
                let freed: Vec<u64> = self
                    .seqs
                    .keys()
                    .copied()
                    .filter(|r| !self.nodes.contains_key(r))
                    .collect();
                let rec = if !freed.is_empty() && rng.below(3) == 0 {
                    freed[rng.below(freed.len())]
                } else {
                    self.next_rec += 1;
                    self.next_rec
                };
                let seq = self.seqs.get(&rec).map_or(1, |s| s + 1);
                self.seqs.insert(rec, seq);
                let dirs = self.dirs();
                let dir = rng.below(4) == 0;
                let node = Node {
                    seq,
                    parent: dirs[rng.below(dirs.len())],
                    name: self.fresh_name(rng, dir),
                    dir,
                    hidden: false,
                };
                self.nodes.insert(rec, node);
                self.upsert(rec, out);
            }
            3 | 4 if !recs.is_empty() => {
                let rec = recs[rng.below(recs.len())];
                let dir = self.nodes[&rec].dir;
                let name = self.fresh_name(rng, dir);
                self.nodes.get_mut(&rec).unwrap().name = name;
                self.upsert(rec, out);
            }
            5 | 6 if !recs.is_empty() => {
                let rec = recs[rng.below(recs.len())];
                let dirs: Vec<u64> = self
                    .dirs()
                    .into_iter()
                    .filter(|&d| !self.is_ancestor(rec, d))
                    .collect();
                let to = dirs[rng.below(dirs.len())];
                self.nodes.get_mut(&rec).unwrap().parent = to;
                self.upsert(rec, out);
            }
            7 if !recs.is_empty() => {
                // Delete a leaf (NTFS deletes children before their folder).
                let leaves: Vec<u64> = recs
                    .iter()
                    .copied()
                    .filter(|&r| !self.nodes.values().any(|n| n.parent == r))
                    .collect();
                if let Some(&rec) = leaves.get(rng.below(leaves.len())) {
                    let seq = self.nodes[&rec].seq;
                    // A stale delete for an older sequence must be ignored.
                    out.push_delete(id(rec, seq.wrapping_add(7)));
                    out.push_delete(id(rec, seq));
                    self.nodes.remove(&rec);
                }
            }
            8 if !recs.is_empty() => {
                let rec = recs[rng.below(recs.len())];
                let n = self.nodes.get_mut(&rec).unwrap();
                n.hidden = !n.hidden;
                self.upsert(rec, out);
            }
            _ if !recs.is_empty() => {
                // Noise: the same state again (most journal records).
                self.upsert(recs[rng.below(recs.len())], out);
            }
            _ => {}
        }
    }
}

fn meta() -> VolumeMeta {
    VolumeMeta {
        drive: 'T',
        volume_serial: 9,
        fs_name: "NTFS".into(),
        method: ScanMethod::Mft,
        journal_id: Some(1),
        next_usn: Some(0),
        indexed_at_unix: 0,
    }
}

fn snap_paths(s: &Snapshot) -> BTreeSet<(String, bool)> {
    (1..s.id_bound())
        .filter(|&i| s.contains(i))
        .map(|i| (s.path(i), s.is_dir(i)))
        .collect()
}

const QUERIES: &[&str] = &[
    "a",
    "_1",
    "ext:txt;rs",
    "folder:",
    "file: !beta",
    "path:gamma",
    "alpha\\",
    "ww:report",
    "*.pdf",
    "regex:\"_\\d{2}$\"",
    "ü | 文",
    "x y",
];

fn results(snaps: &[&Snapshot], q: &str, mode: Mode, sort: Sort) -> Vec<String> {
    let q = Query::parse(q, mode, false).unwrap();
    let r = search(
        snaps,
        &q,
        &SearchOptions {
            sort,
            ..Default::default()
        },
    );
    assert_eq!(r.total, r.hits.len());
    r.hits.iter().map(|h| snaps[h.volume].path(h.idx)).collect()
}

fn check_searches(view: &Snapshot, fresh: &Snapshot, ctx: &str) {
    for q in QUERIES {
        for sort in [Sort::Name, Sort::Path] {
            let a = results(&[view], q, Mode::Substring, sort);
            let b = results(&[fresh], q, Mode::Substring, sort);
            if sort == Sort::Path {
                assert_eq!(a, b, "{ctx}: path sort of {q:?}");
            } else {
                // Equal names may tie in any order: compare names in order and
                // the full set of paths.
                let name = |p: &String| p.rsplit('\\').next().unwrap_or("").to_lowercase();
                assert_eq!(
                    a.iter().map(name).collect::<Vec<_>>(),
                    b.iter().map(name).collect::<Vec<_>>(),
                    "{ctx}: name sort of {q:?}"
                );
                let (sa, sb): (BTreeSet<_>, BTreeSet<_>) =
                    (a.into_iter().collect(), b.into_iter().collect());
                assert_eq!(sa, sb, "{ctx}: {q:?}");
            }
        }
    }
    let fa = results(&[view], "alp", Mode::Fuzzy, Sort::Name);
    let fb = results(&[fresh], "alp", Mode::Fuzzy, Sort::Name);
    assert_eq!(
        fa.iter().collect::<BTreeSet<_>>(),
        fb.iter().collect::<BTreeSet<_>>(),
        "{ctx}: fuzzy"
    );
}

fn run_model(seed: u64, steps: usize) {
    let mut rng = Rng(seed);
    let mut m = Model {
        next_rec: 100,
        ..Default::default()
    };
    let mut scratch = ChangeBatch::new();
    for _ in 0..300 {
        m.step(&mut rng, &mut scratch);
    }
    let mut base = Arc::new(m.build());
    let mut delta = Delta::new(&base);
    let dir = tempfile::tempdir().unwrap();
    let mut batch = ChangeBatch::new();
    let mut done = 0;
    let mut round = 0;
    while done < steps {
        round += 1;
        batch.clear();
        let k = 1 + rng.below(25);
        for _ in 0..k {
            m.step(&mut rng, &mut batch);
        }
        done += k;
        delta.apply(&base, &batch).unwrap();
        let view = Snapshot::with_delta(base.clone(), Arc::new(delta.clone()), round, Some(0));
        let ctx = format!("seed {seed} round {round}");
        assert_eq!(snap_paths(&view), m.paths(), "{ctx}: paths");
        assert_eq!(view.live_len(), m.nodes.len(), "{ctx}: live count");
        for (&rec, n) in &m.nodes {
            let g = view
                .lookup_id(id(rec, n.seq))
                .unwrap_or_else(|| panic!("{ctx}: lookup {rec}"));
            assert_eq!(view.path(g), m.path(rec), "{ctx}: lookup path");
        }
        if round % 3 == 0 {
            check_searches(&view, &Snapshot::from(m.build()), &ctx);
        }
        if rng.below(6) == 0 {
            // Compact, round-trip through the file format, continue on top.
            let c = compact(&view).unwrap();
            let file = dir.path().join("t.ffidx");
            persist::save(&c, &file).unwrap();
            let loaded = persist::load(&file).unwrap();
            let cs = Snapshot::from(loaded);
            assert_eq!(snap_paths(&cs), m.paths(), "{ctx}: after compaction");
            check_searches(&cs, &Snapshot::from(m.build()), &format!("{ctx} compacted"));
            base = cs.base().clone();
            delta = Delta::new(&base);
        }
    }
}

#[test]
fn delta_matches_model_seed_1() {
    run_model(0x9E37_79B9_7F4A_7C15, 1500);
}

#[test]
fn delta_matches_model_seed_2() {
    run_model(0xD1B5_4A32_D192_ED03, 1500);
}

#[test]
fn delta_matches_model_seed_3() {
    run_model(42, 1500);
}
