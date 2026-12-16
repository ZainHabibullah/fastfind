//! Journal-wrap recovery, simulated (SPEC.md §5, Phase 5 acceptance).
//!
//! A fake volume keeps the true tree; a fake feed hands out its changes like
//! a journal would, until it "wraps": changes made after that point are lost
//! from the feed, which then reports a reset. The updater must rescan and
//! end up equal to the true tree, then continue applying changes from the
//! rescan's position. The same runs through `LiveVolume`, including the save
//! on stop and loading the saved file back.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastfind_core::{
    flags, persist, ChangeBatch, ChangeFeed, FeedStatus, IndexBuilder, LivePolicy, LiveVolume,
    RescanFeed, RescanPolicy, ScanMethod, Snapshot, Updater, VolumeIndex, VolumeMeta,
};

const ROOT: u64 = 5 | (5 << 48);

fn id(rec: u64) -> u64 {
    rec | (1 << 48)
}

/// The true state of the fake volume: record -> (parent record, name, dir).
#[derive(Clone, Default)]
struct Volume {
    nodes: BTreeMap<u64, (u64, String, bool)>,
    /// Journal position: one per change made.
    usn: i64,
}

impl Volume {
    fn parent_id(p: u64) -> u64 {
        if p == 5 {
            ROOT
        } else {
            id(p)
        }
    }

    fn index(&self, journal_id: u64) -> VolumeIndex {
        let mut b = IndexBuilder::new(ROOT);
        for (&rec, (parent, name, dir)) in &self.nodes {
            let f = if *dir { flags::DIR } else { 0 };
            b.push(id(rec), Self::parent_id(*parent), name.encode_utf16(), f)
                .unwrap();
        }
        let meta = VolumeMeta {
            drive: 'Z',
            volume_serial: 0xFA4E,
            fs_name: "NTFS".into(),
            method: ScanMethod::Mft,
            journal_id: Some(journal_id),
            next_usn: Some(self.usn),
            indexed_at_unix: 0,
        };
        b.finish(meta).unwrap().0
    }

    fn paths(&self) -> BTreeSet<String> {
        self.nodes
            .keys()
            .map(|&r| {
                let mut parts = Vec::new();
                let mut cur = r;
                while cur != 5 {
                    let (p, name, _) = &self.nodes[&cur];
                    parts.push(name.clone());
                    cur = *p;
                }
                parts.reverse();
                format!("Z:\\{}", parts.join("\\"))
            })
            .collect()
    }
}

enum Event {
    Upsert(u64, u64, String, bool),
    Delete(u64),
}

/// Shared between the test and the feed: the volume plus the journal.
#[derive(Default)]
struct World {
    vol: Volume,
    journal: VecDeque<(i64, Event)>,
    /// Set when the journal "wraps": the feed reports a reset once.
    wrapped: bool,
    journal_id: u64,
    rescans: usize,
}

impl World {
    fn change(&mut self, e: Event) {
        self.vol.usn += 1;
        match &e {
            Event::Upsert(rec, parent, name, dir) => {
                self.vol.nodes.insert(*rec, (*parent, name.clone(), *dir));
            }
            Event::Delete(rec) => {
                self.vol.nodes.remove(rec);
            }
        }
        if !self.wrapped {
            self.journal.push_back((self.vol.usn, e));
        }
    }

    /// The journal wraps: queued and future entries are lost until a rescan.
    fn wrap(&mut self) {
        self.journal.clear();
        self.wrapped = true;
    }
}

#[derive(Debug, thiserror::Error)]
#[error("fake feed error")]
struct FakeError;

struct FakeFeed(Arc<Mutex<World>>);

impl ChangeFeed for FakeFeed {
    type Error = FakeError;

    fn poll(&mut self, out: &mut ChangeBatch) -> Result<FeedStatus, FakeError> {
        let mut w = self.0.lock().unwrap();
        if w.wrapped {
            return Ok(FeedStatus::Reset {
                reason: "simulated journal wrap".into(),
            });
        }
        let mut position = None;
        while let Some((usn, e)) = w.journal.pop_front() {
            match e {
                Event::Upsert(rec, parent, name, dir) => out.push_upsert(
                    id(rec),
                    Volume::parent_id(parent),
                    name.encode_utf16(),
                    if dir { flags::DIR } else { 0 },
                ),
                Event::Delete(rec) => out.push_delete(id(rec)),
            }
            position = Some(usn);
        }
        Ok(FeedStatus::Ok {
            position: position.unwrap_or(w.vol.usn),
            more: false,
        })
    }

    fn rescan(&mut self) -> Result<VolumeIndex, FakeError> {
        let mut w = self.0.lock().unwrap();
        w.wrapped = false;
        w.rescans += 1;
        let jid = w.journal_id;
        Ok(w.vol.index(jid))
    }
}

fn snapshot_paths(s: &Snapshot) -> BTreeSet<String> {
    (1..s.id_bound())
        .filter(|&i| s.contains(i))
        .map(|i| s.path(i))
        .collect()
}

fn initial_world() -> Arc<Mutex<World>> {
    let mut w = World {
        journal_id: 0xAB,
        ..World::default()
    };
    w.vol.nodes.insert(10, (5, "docs".into(), true));
    w.vol.nodes.insert(11, (10, "a.txt".into(), false));
    w.vol.nodes.insert(12, (5, "b.txt".into(), false));
    Arc::new(Mutex::new(w))
}

#[test]
fn updater_rescans_after_a_wrap_and_continues() {
    let world = initial_world();
    let base = world.lock().unwrap().vol.index(0xAB);
    let mut up = Updater::new(base, FakeFeed(Arc::clone(&world)));
    let mut batch = ChangeBatch::new();

    world
        .lock()
        .unwrap()
        .change(Event::Upsert(13, 10, "c.txt".into(), false));
    let st = up.update(&mut batch).unwrap();
    assert!(!st.rescanned);
    assert_eq!(
        snapshot_paths(&up.snapshot()),
        world.lock().unwrap().vol.paths()
    );

    // Changes made while the journal wraps are never seen by the feed.
    {
        let mut w = world.lock().unwrap();
        w.wrap();
        w.change(Event::Delete(11));
        w.change(Event::Upsert(12, 10, "renamed.txt".into(), false));
        w.change(Event::Upsert(14, 5, "new folder".into(), true));
    }
    let st = up.update(&mut batch).unwrap();
    assert!(st.rescanned);
    let truth = world.lock().unwrap().vol.paths();
    assert_eq!(snapshot_paths(&up.snapshot()), truth);
    assert_eq!(up.position(), Some(world.lock().unwrap().vol.usn));
    assert_eq!(world.lock().unwrap().rescans, 1);

    // After the rescan, journal changes apply again from the new position.
    world
        .lock()
        .unwrap()
        .change(Event::Upsert(15, 14, "inside.md".into(), false));
    let st = up.update(&mut batch).unwrap();
    assert!(!st.rescanned);
    assert_eq!(st.applied, 1);
    assert!(snapshot_paths(&up.snapshot()).contains("Z:\\new folder\\inside.md"));
    assert_eq!(
        snapshot_paths(&up.snapshot()),
        world.lock().unwrap().vol.paths()
    );
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn live_volume_recovers_from_a_wrap_and_saves_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let save = dir.path().join("z.ffidx");
    let world = initial_world();
    let base = world.lock().unwrap().vol.index(0xAB);
    let policy = LivePolicy {
        poll_interval: Duration::from_millis(5),
        save_path: Some(save.clone()),
        ..LivePolicy::default()
    };
    let live = LiveVolume::start(
        Updater::new(base, FakeFeed(Arc::clone(&world))),
        policy,
        |_| {},
    );

    world
        .lock()
        .unwrap()
        .change(Event::Upsert(13, 5, "first.txt".into(), false));
    wait_until("first change", || {
        snapshot_paths(&live.snapshot()).contains("Z:\\first.txt")
    });

    {
        let mut w = world.lock().unwrap();
        w.wrap();
        w.change(Event::Delete(10));
        w.change(Event::Delete(11));
        w.change(Event::Upsert(16, 5, "after wrap.txt".into(), false));
    }
    wait_until("rescan", || live.status().rescans == 1);
    let truth = world.lock().unwrap().vol.paths();
    wait_until("rescanned snapshot", || {
        snapshot_paths(&live.snapshot()) == truth
    });
    assert!(live.status().last_error.is_none());

    world
        .lock()
        .unwrap()
        .change(Event::Upsert(17, 5, "later.txt".into(), false));
    wait_until("change after rescan", || {
        snapshot_paths(&live.snapshot()).contains("Z:\\later.txt")
    });

    live.stop().unwrap();
    let loaded = persist::load(&save).unwrap();
    assert_eq!(loaded.meta().next_usn, Some(world.lock().unwrap().vol.usn));
    assert_eq!(
        snapshot_paths(&Snapshot::from(loaded)),
        world.lock().unwrap().vol.paths()
    );
}

#[test]
fn rescan_feed_waits_for_a_change_and_spaces_scans() {
    let changed = Arc::new(AtomicBool::new(false));
    let scans = Arc::new(Mutex::new(0usize));
    let s2 = Arc::clone(&scans);
    let vol = initial_world().lock().unwrap().vol.clone();
    let scan = move || -> Result<VolumeIndex, FakeError> {
        *s2.lock().unwrap() += 1;
        std::thread::sleep(Duration::from_millis(20));
        Ok(vol.index(0))
    };
    let policy = RescanPolicy {
        min_interval: Duration::ZERO,
        scan_time_factor: 3,
        max_interval: None,
    };
    let mut feed = RescanFeed::new(scan, Arc::clone(&changed), policy, Duration::ZERO);
    let mut batch = ChangeBatch::new();
    // Nothing changed: no rescan.
    assert!(matches!(
        feed.poll(&mut batch).unwrap(),
        FeedStatus::Ok { .. }
    ));
    changed.store(true, Ordering::Release);
    assert!(matches!(
        feed.poll(&mut batch).unwrap(),
        FeedStatus::Reset { .. }
    ));
    feed.rescan().unwrap();
    assert!(!changed.load(Ordering::Acquire), "rescan clears the flag");
    // The scan took ~20 ms, so the next may start ~60 ms later at the earliest.
    assert!(feed.spacing() >= Duration::from_millis(60));
    changed.store(true, Ordering::Release);
    assert!(matches!(
        feed.poll(&mut batch).unwrap(),
        FeedStatus::Ok { .. }
    ));
    std::thread::sleep(feed.spacing());
    assert!(matches!(
        feed.poll(&mut batch).unwrap(),
        FeedStatus::Reset { .. }
    ));
    assert_eq!(*scans.lock().unwrap(), 1);

    // With no watcher, max_interval forces a periodic rescan.
    let changed = Arc::new(AtomicBool::new(false));
    let vol = initial_world().lock().unwrap().vol.clone();
    let mut periodic = RescanFeed::new(
        move || -> Result<VolumeIndex, FakeError> { Ok(vol.index(0)) },
        changed,
        RescanPolicy {
            min_interval: Duration::ZERO,
            scan_time_factor: 0,
            max_interval: Some(Duration::from_millis(30)),
        },
        Duration::ZERO,
    );
    assert!(matches!(
        periodic.poll(&mut batch).unwrap(),
        FeedStatus::Ok { .. }
    ));
    std::thread::sleep(Duration::from_millis(40));
    assert!(matches!(
        periodic.poll(&mut batch).unwrap(),
        FeedStatus::Reset { .. }
    ));
}
