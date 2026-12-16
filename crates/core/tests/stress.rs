//! Concurrency stress: a live volume applies a stream of random changes
//! (with frequent compactions) while several threads search it. Every
//! result must be internally consistent with the snapshot it came from,
//! whatever the timing.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastfind_core::{
    search, ChangeBatch, ChangeFeed, FeedStatus, LivePolicy, LiveVolume, Mode, Query,
    SearchOptions, Snapshot, Sort, Updater, VolumeIndex,
};

#[derive(Debug, thiserror::Error)]
#[error("never fails")]
struct NoError;

/// Emits a burst of renames, creates and deletes on every poll.
struct Churn {
    ids: Vec<(u64, u64)>,
    created: Vec<u64>,
    next_rec: u64,
    root: u64,
    state: u64,
    position: i64,
    emitted: Arc<AtomicUsize>,
}

impl Churn {
    fn rng(&mut self) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }
}

impl ChangeFeed for Churn {
    type Error = NoError;

    fn poll(&mut self, out: &mut ChangeBatch) -> Result<FeedStatus, NoError> {
        for _ in 0..40 {
            let r = self.rng();
            match r % 4 {
                // Rename an original entry (keeps its parent).
                0 | 1 => {
                    let (id, parent) = self.ids[(r >> 8) as usize % self.ids.len()];
                    let name = format!("zq{} renamed.txt", r % 1000);
                    out.push_upsert(id, parent, name.encode_utf16(), 0);
                }
                // Create a file in the root.
                2 => {
                    let id = self.next_rec | (1 << 48);
                    self.next_rec += 1;
                    self.created.push(id);
                    let name = format!("zq new {}.rs", r % 1000);
                    out.push_upsert(id, self.root, name.encode_utf16(), 0);
                }
                // Delete one created earlier.
                _ => {
                    if !self.created.is_empty() {
                        let at = (r >> 8) as usize % self.created.len();
                        out.push_delete(self.created.swap_remove(at));
                    }
                }
            }
            self.position += 1;
        }
        self.emitted.fetch_add(40, Ordering::Relaxed);
        Ok(FeedStatus::Ok {
            position: self.position,
            more: false,
        })
    }

    fn rescan(&mut self) -> Result<VolumeIndex, NoError> {
        unreachable!("this feed never resets")
    }
}

/// Checks one search result against the snapshot it was run on.
fn check(snap: &Snapshot, text: &str, sort: Sort) -> usize {
    let q = Query::parse(text, Mode::Substring, false).unwrap();
    let opts = SearchOptions {
        sort,
        ..SearchOptions::default()
    };
    let r = search(&[snap], &q, &opts);
    assert_eq!(r.hits.len(), r.total);
    let mut seen = std::collections::HashSet::new();
    for h in &r.hits {
        assert!(snap.contains(h.idx), "hit {} does not exist", h.idx);
        assert!(seen.insert(h.idx), "hit {} listed twice", h.idx);
        let name = snap.folded_name(h.idx);
        assert!(
            name.windows(text.len()).any(|w| w == text.as_bytes()),
            "{:?} does not contain {text:?}",
            String::from_utf8_lossy(name)
        );
        assert!(!snap.path(h.idx).is_empty());
    }
    if sort == Sort::Name {
        let key = |i: u32| (snap.folded_name(i), snap.name(i));
        assert!(
            r.hits.windows(2).all(|w| key(w[0].idx) <= key(w[1].idx)),
            "results for {text:?} are not in name order"
        );
    }
    // Nothing that matches was left out.
    let expect = (1..snap.id_bound())
        .filter(|&i| {
            snap.contains(i)
                && snap
                    .folded_name(i)
                    .windows(text.len())
                    .any(|w| w == text.as_bytes())
        })
        .count();
    assert_eq!(r.hits.len(), expect, "wrong number of hits for {text:?}");
    r.hits.len()
}

#[test]
fn searches_stay_consistent_while_the_volume_changes() {
    let ix = fastfind_core::synth::generate(20_000, 21).unwrap();
    let mut by_idx = vec![0u64; ix.len()];
    for (id, idx) in ix.file_ids() {
        by_idx[idx as usize] = id;
    }
    let ids: Vec<(u64, u64)> = (1..ix.len() as u32)
        .filter(|&i| !ix.entry(i).is_dir())
        .map(|i| (by_idx[i as usize], by_idx[ix.entry(i).parent as usize]))
        .collect();
    let max_rec = by_idx.iter().map(|id| id & 0xFFFF_FFFF_FFFF).max().unwrap();
    let emitted = Arc::new(AtomicUsize::new(0));
    let feed = Churn {
        ids,
        created: Vec::new(),
        next_rec: max_rec + 1,
        root: by_idx[0],
        state: 0x9E37_79B9_7F4A_7C15,
        position: 0,
        emitted: Arc::clone(&emitted),
    };
    let policy = LivePolicy {
        poll_interval: Duration::from_millis(2),
        // Compact often, so readers cross many base swaps.
        compact_size: 400,
        ..LivePolicy::default()
    };
    let live = Arc::new(LiveVolume::start(Updater::new(ix, feed), policy, |_| {}));

    let stop = Arc::new(AtomicBool::new(false));
    let searches = Arc::new(AtomicUsize::new(0));
    let readers: Vec<_> = (0..4)
        .map(|t| {
            let (live, stop, searches) =
                (Arc::clone(&live), Arc::clone(&stop), Arc::clone(&searches));
            std::thread::spawn(move || {
                let mut last_generation = 0;
                let mut round = t;
                while !stop.load(Ordering::Relaxed) {
                    let snap = live.snapshot();
                    assert!(
                        snap.generation() >= last_generation,
                        "generation went backwards"
                    );
                    last_generation = snap.generation();
                    let text = ["zq", "e", "renamed", "rs"][round % 4];
                    let sort = if round % 3 == 0 {
                        Sort::Path
                    } else {
                        Sort::Name
                    };
                    check(&snap, text, sort);
                    searches.fetch_add(1, Ordering::Relaxed);
                    round += 1;
                }
            })
        })
        .collect();

    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(2500) {
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().expect("a reader thread panicked");
    }
    let status = live.status();
    assert!(status.last_error.is_none(), "{:?}", status.last_error);
    assert!(
        status.compactions >= 3,
        "only {} compactions",
        status.compactions
    );
    assert!(emitted.load(Ordering::Relaxed) > 2_000);
    assert!(searches.load(Ordering::Relaxed) > 20);
    // The final state still matches a search.
    let final_hits = check(&live.snapshot(), "zq", Sort::Name);
    assert!(final_hits > 0);
}
