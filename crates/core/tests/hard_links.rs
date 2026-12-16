//! Files with several hard links: the index (base, delta, compaction and the
//! saved file) must list every name of such a file and keep the set current
//! through link, unlink, rename and delete changes. Checked against a simple
//! model over random change sequences.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use fastfind_core::compact::compact;
use fastfind_core::{
    flags, persist, ChangeBatch, Delta, IndexBuilder, ScanMethod, Snapshot, VolumeIndex, VolumeMeta,
};

const ROOT_ID: u64 = 5 | (5 << 48);
const DIRS: u64 = 6;

fn id(rec: u64, seq: u16) -> u64 {
    rec | (u64::from(seq) << 48)
}

fn dir_id(d: u64) -> u64 {
    id(10 + d, 1)
}

fn u(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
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
        (self.next() % n as u64) as usize
    }
}

/// One file: its sequence number and its names as (directory, name).
#[derive(Clone, Default)]
struct File {
    seq: u16,
    links: Vec<(u64, String)>,
}

#[derive(Default)]
struct Model {
    files: BTreeMap<u64, File>,
    next_rec: u64,
    next_name: u64,
}

impl Model {
    fn fresh(&mut self) -> String {
        self.next_name += 1;
        format!("n{}.txt", self.next_name)
    }

    fn paths(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = (0..DIRS).map(|d| format!("T:\\d{d}")).collect();
        for f in self.files.values() {
            for (d, name) in &f.links {
                out.insert(format!("T:\\d{d}\\{name}"));
            }
        }
        out
    }

    fn link_total(&self) -> usize {
        self.files.values().map(|f| f.links.len()).sum()
    }

    fn build(&self) -> VolumeIndex {
        let mut b = IndexBuilder::new(ROOT_ID);
        for d in 0..DIRS {
            b.push(dir_id(d), ROOT_ID, u(&format!("d{d}")), flags::DIR)
                .unwrap();
        }
        for (&rec, f) in &self.files {
            let (d, name) = &f.links[0];
            b.push(id(rec, f.seq), dir_id(*d), u(name), 0).unwrap();
        }
        // Every name again, as the link scan reports them (the first name
        // included, and some twice): duplicates must be dropped.
        for (&rec, f) in &self.files {
            if f.links.len() < 2 {
                continue;
            }
            for (d, name) in f.links.iter().chain(f.links.iter().take(1)) {
                b.push_link(id(rec, f.seq), dir_id(*d), &u(name)).unwrap();
            }
        }
        let meta = VolumeMeta {
            drive: 'T',
            volume_serial: 9,
            fs_name: "NTFS".into(),
            method: ScanMethod::Mft,
            journal_id: Some(1),
            next_usn: Some(0),
            indexed_at_unix: 0,
        };
        b.finish(meta).unwrap().0
    }

    /// One random change, applied to the model and written to `out` the way
    /// the journal reports it.
    fn step(&mut self, rng: &mut Rng, out: &mut ChangeBatch) {
        let recs: Vec<u64> = self.files.keys().copied().collect();
        let pick = |rng: &mut Rng| recs[rng.below(recs.len())];
        match rng.below(100) {
            // Create a file.
            0..=19 => {
                self.next_rec += 1;
                let (rec, d, name) = (self.next_rec, rng.below(DIRS as usize) as u64, self.fresh());
                out.push_upsert(id(rec, 1), dir_id(d), u(&name), 0);
                self.files.insert(
                    rec,
                    File {
                        seq: 1,
                        links: vec![(d, name)],
                    },
                );
            }
            // Add a hard link: known to exist, or "something changed".
            20..=44 if !recs.is_empty() => {
                let rec = pick(rng);
                let (d, name) = (rng.below(DIRS as usize) as u64, self.fresh());
                let f = self.files.get_mut(&rec).unwrap();
                if rng.below(2) == 0 {
                    out.push_link(id(rec, f.seq), dir_id(d), u(&name), 0);
                    // Reported twice: adding a name the file has changes nothing.
                    out.push_link(id(rec, f.seq), dir_id(d), u(&name), 0);
                } else {
                    out.push_link_change(id(rec, f.seq), dir_id(d), u(&name), 0);
                }
                f.links.push((d, name));
            }
            // Remove one name of a file that has several.
            45..=59 if !recs.is_empty() => {
                let rec = pick(rng);
                let f = self.files.get_mut(&rec).unwrap();
                if f.links.len() < 2 {
                    return;
                }
                let (d, name) = f.links.remove(rng.below(f.links.len()));
                if rng.below(2) == 0 {
                    out.push_unlink(id(rec, f.seq), dir_id(d), u(&name));
                    out.push_unlink(id(rec, f.seq), dir_id(d), u(&name));
                } else {
                    out.push_link_change(id(rec, f.seq), dir_id(d), u(&name), 0);
                }
            }
            // Rename or move one name.
            60..=79 if !recs.is_empty() => {
                let rec = pick(rng);
                let (d2, name2) = (rng.below(DIRS as usize) as u64, self.fresh());
                let f = self.files.get_mut(&rec).unwrap();
                let k = rng.below(f.links.len());
                let (d, name) = f.links[k].clone();
                out.push_rename_from(id(rec, f.seq), dir_id(d), u(&name));
                out.push_upsert(id(rec, f.seq), dir_id(d2), u(&name2), 0);
                // The close record repeats the new name.
                out.push_upsert(id(rec, f.seq), dir_id(d2), u(&name2), 0);
                f.links[k] = (d2, name2);
            }
            // A record that only restates one existing name (a write, say).
            80..=87 if !recs.is_empty() => {
                let rec = pick(rng);
                let f = &self.files[&rec];
                let (d, name) = &f.links[rng.below(f.links.len())];
                out.push_upsert(id(rec, f.seq), dir_id(*d), u(name), 0);
            }
            // Delete the file: every name goes.
            88..=94 if !recs.is_empty() => {
                let rec = pick(rng);
                let f = self.files.remove(&rec).unwrap();
                out.push_delete(id(rec, f.seq));
            }
            // The record number is reused by a new file.
            95..=99 if !recs.is_empty() => {
                let rec = pick(rng);
                let (d, name) = (rng.below(DIRS as usize) as u64, self.fresh());
                let seq = self.files[&rec].seq + 1;
                out.push_upsert(id(rec, seq), dir_id(d), u(&name), 0);
                self.files.insert(
                    rec,
                    File {
                        seq,
                        links: vec![(d, name)],
                    },
                );
            }
            _ => {}
        }
    }
}

fn snap_paths(s: &Snapshot) -> BTreeSet<String> {
    (1..s.id_bound())
        .filter(|&i| s.contains(i))
        .map(|i| s.path(i))
        .collect()
}

fn run(seed: u64, steps: usize) {
    let mut rng = Rng(seed);
    let mut m = Model {
        next_rec: 100,
        ..Default::default()
    };
    let mut scratch = ChangeBatch::new();
    for _ in 0..200 {
        m.step(&mut rng, &mut scratch);
    }
    let mut base = Arc::new(m.build());
    assert_eq!(snap_paths(&Snapshot::new(base.clone())), m.paths(), "built");
    assert_eq!(
        base.len() - 1,
        DIRS as usize + m.link_total(),
        "no duplicate names"
    );
    let mut delta = Delta::new(&base);
    let dir = tempfile::tempdir().unwrap();
    let mut batch = ChangeBatch::new();
    let (mut done, mut round) = (0, 0);
    while done < steps {
        round += 1;
        batch.clear();
        let k = 1 + rng.below(20);
        for _ in 0..k {
            m.step(&mut rng, &mut batch);
        }
        done += k;
        delta.apply(&base, &batch).unwrap();
        let view = Snapshot::with_delta(base.clone(), Arc::new(delta.clone()), round, Some(0));
        let ctx = format!("seed {seed} round {round}");
        assert_eq!(snap_paths(&view), m.paths(), "{ctx}: paths");
        assert_eq!(
            view.live_len(),
            DIRS as usize + m.link_total(),
            "{ctx}: count"
        );
        for (&rec, f) in &m.files {
            assert!(
                view.lookup_id(id(rec, f.seq)).is_some(),
                "{ctx}: lookup {rec}"
            );
        }
        if rng.below(5) == 0 {
            let c = compact(&view).unwrap();
            assert_eq!(
                c.link_count(),
                m.files.values().map(|f| f.links.len() - 1).sum::<usize>(),
                "{ctx}: links after compaction"
            );
            let file = dir.path().join("t.ffidx");
            persist::save(&c, &file).unwrap();
            let cs = Snapshot::from(persist::load(&file).unwrap());
            assert_eq!(
                snap_paths(&cs),
                m.paths(),
                "{ctx}: after compaction and reload"
            );
            base = cs.base().clone();
            delta = Delta::new(&base);
        }
    }
}

#[test]
fn hard_links_match_model_seed_1() {
    run(0x1234_5678_9ABC_DEF1, 4000);
}

#[test]
fn hard_links_match_model_seed_2() {
    run(0x0BAD_C0FF_EE15_600D, 4000);
}

#[test]
fn hard_links_match_model_seed_3() {
    run(0x7777_1111_2222_3333, 4000);
}

/// A journal replayed over an index that already contains its effects (the
/// scan saw the later state) must not change anything.
#[test]
fn replaying_known_changes_is_a_no_op() {
    let mut m = Model {
        next_rec: 100,
        ..Default::default()
    };
    let mut rng = Rng(42);
    let mut batch = ChangeBatch::new();
    for _ in 0..150 {
        m.step(&mut rng, &mut batch);
    }
    let base = Arc::new(m.build());
    let mut replay = ChangeBatch::new();
    for (&rec, f) in &m.files {
        for (d, name) in &f.links {
            replay.push_link(id(rec, f.seq), dir_id(*d), u(name), 0);
            replay.push_upsert(id(rec, f.seq), dir_id(*d), u(name), 0);
        }
        replay.push_rename_from(id(rec, f.seq), dir_id(0), u("gone-old-name"));
        replay.push_unlink(id(rec, f.seq), dir_id(0), u("gone-link"));
    }
    let mut delta = Delta::new(&base);
    assert_eq!(delta.apply(&base, &replay).unwrap(), 0);
    let view = Snapshot::with_delta(base, Arc::new(delta), 1, Some(0));
    assert_eq!(snap_paths(&view), m.paths());
}
