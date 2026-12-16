//! Everything off the UI thread: loading and live-updating the volumes, and
//! the search worker. The UI thread only sends requests and reads the latest
//! published [`ResultSet`]; it never waits on a query, a load or a scan.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use eframe::egui;
use fastfind_core::{
    persist, search, ChangeBatch, ChangeFeed, Hit, LivePolicy, LiveVolume, Mode, Query, ScanMethod,
    SearchOptions, Snapshot, Sort, Updater, VolumeIndex,
};
use fastfind_ntfs::UsnFeed;

/// Re-runs of the current query caused by live changes happen at most this
/// often, so a busy disk cannot keep the worker permanently busy.
const DATA_RERUN_INTERVAL: Duration = Duration::from_millis(300);

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one volume is doing, for the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VolStatus {
    /// Saved index loaded; not updated from the journal (not elevated, or
    /// catch-up not started yet). `indexed_at_unix` is when it was built.
    Saved {
        indexed_at_unix: u64,
    },
    CatchingUp,
    Scanning,
    Live,
    /// Walked (no journal access or no journal); rescanned after changes.
    LiveWalk,
    Synthetic,
    Failed(String),
}

enum Source {
    Live(LiveVolume),
    Static(Arc<Snapshot>),
}

impl Source {
    fn snapshot(&self) -> Arc<Snapshot> {
        match self {
            Source::Live(l) => l.snapshot(),
            Source::Static(s) => Arc::clone(s),
        }
    }
}

/// One search request from the UI.
#[derive(Clone, Debug)]
pub struct Request {
    pub id: u64,
    pub text: String,
    pub mode: Mode,
    pub case: bool,
    pub sort: Sort,
    /// Search only this drive (`None`: all).
    pub drive: Option<char>,
}

/// The latest search result. `hits` index into `snaps`, which are kept alive
/// with it, so paths stay valid however the volumes change meanwhile.
pub struct ResultSet {
    pub request_id: u64,
    pub snaps: Arc<Vec<Arc<Snapshot>>>,
    pub hits: Arc<Vec<Hit>>,
    /// Query parse error; `hits` are then the previous request's.
    pub error: Option<String>,
    pub elapsed: Duration,
    /// Entries searched (all volumes).
    pub entries: usize,
}

impl ResultSet {
    fn empty() -> Self {
        Self {
            request_id: 0,
            snaps: Arc::new(Vec::new()),
            hits: Arc::new(Vec::new()),
            error: None,
            elapsed: Duration::ZERO,
            entries: 0,
        }
    }
}

enum Msg {
    Query(Request),
    DataChanged,
    Quit,
}

struct Shared {
    sources: Mutex<Vec<(char, Arc<Source>)>>,
    watchers: Mutex<Vec<fastfind_ntfs::ChangeWatcher>>,
    status: Mutex<BTreeMap<char, VolStatus>>,
    notes: Mutex<Vec<String>>,
    results: ArcSwap<ResultSet>,
    /// Set by the UI when a newer request is sent; the running search stops.
    cancel: AtomicBool,
    /// Bumped on every published change (any volume).
    data_version: AtomicU64,
    quitting: AtomicBool,
    startup_done: AtomicBool,
    /// Startup ready time (all volumes searchable, live where possible).
    ready_after: Mutex<Option<Duration>>,
    ctx: egui::Context,
}

impl Shared {
    fn set_status(&self, drive: char, s: VolStatus) {
        lock(&self.status).insert(drive, s);
        self.ctx.request_repaint();
    }

    fn note(&self, s: String) {
        tracing::info!("{s}");
        lock(&self.notes).push(s);
        self.ctx.request_repaint();
    }

    /// Adds or replaces the source for `drive` (kept in drive order).
    fn put_source(&self, drive: char, src: Source) -> Option<Arc<Source>> {
        let mut v = lock(&self.sources);
        let src = Arc::new(src);
        let old = match v.iter_mut().find(|(d, _)| *d == drive) {
            Some(slot) => Some(std::mem::replace(&mut slot.1, src)),
            None => {
                v.push((drive, src));
                v.sort_by_key(|(d, _)| *d);
                None
            }
        };
        self.data_version.fetch_add(1, Ordering::Relaxed);
        old
    }
}

/// How the backend gets its data.
#[derive(Clone, Debug)]
pub enum StartMode {
    /// Saved indexes, caught up and kept live when elevated.
    Saved,
    /// A generated index of this many entries (benchmarks; no disk access).
    Synthetic(usize),
}

pub struct Backend {
    shared: Arc<Shared>,
    tx: Sender<Msg>,
    worker: Option<JoinHandle<()>>,
    next_id: u64,
    pub elevated: bool,
}

impl Backend {
    pub fn start(ctx: egui::Context, mode: StartMode, started: Instant) -> Self {
        let shared = Arc::new(Shared {
            sources: Mutex::new(Vec::new()),
            watchers: Mutex::new(Vec::new()),
            status: Mutex::new(BTreeMap::new()),
            notes: Mutex::new(Vec::new()),
            results: ArcSwap::from_pointee(ResultSet::empty()),
            cancel: AtomicBool::new(false),
            data_version: AtomicU64::new(0),
            quitting: AtomicBool::new(false),
            startup_done: AtomicBool::new(false),
            ready_after: Mutex::new(None),
            ctx,
        });
        let (tx, rx) = mpsc::channel();
        let elevated = fastfind_ntfs::is_elevated();

        let worker = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("fastfind-search".into())
                .spawn(move || worker_loop(&shared, &rx))
        };
        let worker = match worker {
            Ok(h) => Some(h),
            Err(e) => {
                shared.note(format!("cannot start the search thread: {e}"));
                None
            }
        };

        {
            let sh = Arc::clone(&shared);
            let tx = tx.clone();
            let spawned = std::thread::Builder::new()
                .name("fastfind-startup".into())
                .spawn(move || {
                    match mode {
                        StartMode::Saved => startup_saved(&sh, &tx, elevated),
                        StartMode::Synthetic(n) => startup_synthetic(&sh, &tx, n),
                    }
                    *lock(&sh.ready_after) = Some(started.elapsed());
                    sh.startup_done.store(true, Ordering::Release);
                    let _ = tx.send(Msg::DataChanged);
                    sh.ctx.request_repaint();
                });
            if let Err(e) = spawned {
                shared.note(format!("cannot start the loader thread: {e}"));
            }
        }

        Self {
            shared,
            tx,
            worker,
            next_id: 0,
            elevated,
        }
    }

    /// Sends a new query; any running search is cancelled. Returns its id.
    pub fn submit(
        &mut self,
        text: &str,
        mode: Mode,
        case: bool,
        sort: Sort,
        drive: Option<char>,
    ) -> u64 {
        self.next_id += 1;
        self.shared.cancel.store(true, Ordering::Release);
        let _ = self.tx.send(Msg::Query(Request {
            id: self.next_id,
            text: text.to_string(),
            mode,
            case,
            sort,
            drive,
        }));
        self.next_id
    }

    /// The latest published result (cheap: an `Arc` clone).
    pub fn results(&self) -> Arc<ResultSet> {
        self.shared.results.load_full()
    }

    pub fn statuses(&self) -> Vec<(char, VolStatus)> {
        lock(&self.shared.status)
            .iter()
            .map(|(d, s)| (*d, s.clone()))
            .collect()
    }

    pub fn notes(&self) -> Vec<String> {
        lock(&self.shared.notes).clone()
    }

    pub fn data_version(&self) -> u64 {
        self.shared.data_version.load(Ordering::Relaxed)
    }

    pub fn startup_done(&self) -> bool {
        self.shared.startup_done.load(Ordering::Acquire)
    }

    pub fn ready_after(&self) -> Option<Duration> {
        *lock(&self.shared.ready_after)
    }

    /// Stops the worker and the live volumes. Live volumes save their index
    /// as they stop.
    pub fn shutdown(&mut self) {
        self.shared.quitting.store(true, Ordering::Release);
        self.shared.cancel.store(true, Ordering::Release);
        let _ = self.tx.send(Msg::Quit);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        drop(std::mem::take(&mut *lock(&self.shared.watchers)));
        let sources = std::mem::take(&mut *lock(&self.shared.sources));
        let t = Instant::now();
        let n = sources.len();
        drop(sources);
        tracing::info!(volumes = n, ms = t.elapsed().as_millis(), "volumes stopped");
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.shutdown();
        }
    }
}

// ------------------------------------------------------------------ startup

fn startup_synthetic(shared: &Shared, tx: &Sender<Msg>, n: usize) {
    let t = Instant::now();
    match fastfind_core::synth::generate(n, 42) {
        Ok(ix) => {
            let drive = ix.meta().drive;
            shared.put_source(drive, Source::Static(Arc::new(Snapshot::from(ix))));
            shared.set_status(drive, VolStatus::Synthetic);
            shared.note(format!(
                "synthetic index: {n} entries generated in {} ms",
                t.elapsed().as_millis()
            ));
        }
        Err(e) => shared.note(format!("synthetic index failed: {e}")),
    }
    let _ = tx.send(Msg::DataChanged);
}

fn startup_saved(shared: &Arc<Shared>, tx: &Sender<Msg>, elevated: bool) {
    let dir = match fastfind_ntfs::index_dir() {
        Ok(d) => d,
        Err(e) => {
            shared.note(format!("cannot find the index folder: {e}"));
            return;
        }
    };
    let dirs = match fastfind_ntfs::index_load_dirs() {
        Ok(d) => d,
        Err(e) => {
            shared.note(format!("cannot use the index folder: {e}"));
            return;
        }
    };
    let t = Instant::now();
    let (indexes, bad) = persist::load_dirs(&dirs, &[]);
    for (p, e) in bad {
        shared.note(format!("ignoring unreadable index {}: {e}", p.display()));
    }
    tracing::info!(
        volumes = indexes.len(),
        ms = t.elapsed().as_millis(),
        "indexes loaded"
    );

    // Make every saved volume searchable at once; catch-up comes after.
    let mut bases: Vec<Arc<VolumeIndex>> = Vec::with_capacity(indexes.len());
    for ix in indexes {
        let drive = ix.meta().drive;
        let indexed_at_unix = ix.meta().indexed_at_unix;
        let base = Arc::new(ix);
        shared.put_source(
            drive,
            Source::Static(Arc::new(Snapshot::new(Arc::clone(&base)))),
        );
        shared.set_status(drive, VolStatus::Saved { indexed_at_unix });
        bases.push(base);
    }
    let _ = tx.send(Msg::DataChanged);

    // Fixed drives with no saved index are indexed now: from the MFT when
    // elevated and NTFS, otherwise by walking.
    let indexed: Vec<char> = bases.iter().map(|b| b.meta().drive).collect();
    let missing: Vec<char> = fastfind_ntfs::fixed_drives()
        .into_iter()
        .filter(|d| !indexed.contains(&d.letter))
        .map(|d| d.letter)
        .collect();

    let dir = dir.as_path();
    std::thread::scope(|s| {
        for base in bases {
            let ntfs = base.meta().fs_name.eq_ignore_ascii_case("NTFS");
            match base.meta().method {
                // Journal catch-up, then live from the journal.
                ScanMethod::Mft if elevated => {
                    s.spawn(move || go_live_saved(shared, tx, dir, base));
                }
                // Saved MFT index, no journal access: shown as saved.
                ScanMethod::Mft => {}
                // A walked NTFS drive gets the MFT index once elevated.
                ScanMethod::Walk if elevated && ntfs => {
                    let drive = base.meta().drive;
                    s.spawn(move || go_live_scanned(shared, tx, dir, drive, elevated));
                }
                ScanMethod::Walk => {
                    s.spawn(move || go_live_walk(shared, tx, dir, base, Duration::ZERO));
                }
            }
        }
        for drive in missing {
            s.spawn(move || go_live_scanned(shared, tx, dir, drive, elevated));
        }
    });
}

fn live_policy(dir: &Path, ix: &VolumeIndex) -> LivePolicy {
    LivePolicy {
        save_path: Some(dir.join(persist::index_file_name(ix.meta()))),
        ..LivePolicy::default()
    }
}

fn start_live<F: ChangeFeed + 'static>(
    shared: &Arc<Shared>,
    tx: &Sender<Msg>,
    drive: char,
    up: Updater<F>,
    dir: &Path,
    status: VolStatus,
) {
    if shared.quitting.load(Ordering::Acquire) {
        return;
    }
    let policy = live_policy(dir, up.base());
    let weak: Weak<Shared> = Arc::downgrade(shared);
    let tx = tx.clone();
    let live = LiveVolume::start(up, policy, move |_snap| {
        if let Some(sh) = weak.upgrade() {
            sh.data_version.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(Msg::DataChanged);
        }
    });
    shared.put_source(drive, Source::Live(live));
    shared.set_status(drive, status);
}

/// Keeps a walked volume current: rescans after the root watcher sees a
/// change (no journal access, or no journal).
fn go_live_walk(
    shared: &Arc<Shared>,
    tx: &Sender<Msg>,
    dir: &Path,
    base: Arc<VolumeIndex>,
    last_scan_took: Duration,
) {
    let drive = base.meta().drive;
    let (feed, watcher) = fastfind_ntfs::walk_feed(drive, last_scan_took);
    if let Some(w) = watcher {
        lock(&shared.watchers).push(w);
    }
    start_live(
        shared,
        tx,
        drive,
        Updater::from_shared(base, feed),
        dir,
        VolStatus::LiveWalk,
    );
}

fn go_live_saved(shared: &Arc<Shared>, tx: &Sender<Msg>, dir: &Path, base: Arc<VolumeIndex>) {
    let drive = base.meta().drive;
    let indexed_at_unix = base.meta().indexed_at_unix;
    shared.set_status(drive, VolStatus::CatchingUp);
    let feed = match UsnFeed::open(base.meta()) {
        Ok(f) => f,
        Err(e) => {
            shared.note(format!(
                "{drive}: journal not opened, showing the saved index: {e}"
            ));
            shared.set_status(drive, VolStatus::Saved { indexed_at_unix });
            return;
        }
    };
    let mut up = Updater::from_shared(base, feed);
    let t = Instant::now();
    match up.update(&mut ChangeBatch::new()) {
        Ok(st) => {
            tracing::info!(%drive, records = st.records, applied = st.applied, rescanned = st.rescanned, ms = t.elapsed().as_millis(), "caught up");
            if st.rescanned {
                shared.note(format!("{drive}: journal was reset; rescanned the volume"));
            }
            start_live(shared, tx, drive, up, dir, VolStatus::Live);
        }
        Err(e) => {
            shared.note(format!(
                "{drive}: journal catch-up failed, showing the saved index: {e}"
            ));
            shared.set_status(drive, VolStatus::Saved { indexed_at_unix });
        }
    }
}

fn save_index(shared: &Shared, dir: &Path, ix: &VolumeIndex) {
    let path: PathBuf = dir.join(persist::index_file_name(ix.meta()));
    if let Err(e) = std::fs::create_dir_all(dir)
        .map_err(|e| e.to_string())
        .and_then(|()| persist::save(ix, &path).map_err(|e| e.to_string()))
    {
        shared.note(format!("{}: index not saved: {e}", ix.meta().drive));
    }
}

fn go_live_scanned(
    shared: &Arc<Shared>,
    tx: &Sender<Msg>,
    dir: &Path,
    drive: char,
    elevated: bool,
) {
    shared.set_status(drive, VolStatus::Scanning);
    let t = Instant::now();
    let ix = match fastfind_ntfs::index_drive(drive, elevated) {
        Ok((ix, fastfind_ntfs::IndexOutcome::Walk { report, why })) => {
            tracing::info!(%drive, %why, entries = ix.len(), ms = report.elapsed.as_millis(), "walked");
            let base = Arc::new(ix);
            shared.put_source(
                drive,
                Source::Static(Arc::new(Snapshot::new(Arc::clone(&base)))),
            );
            save_index(shared, dir, &base);
            go_live_walk(shared, tx, dir, base, report.elapsed);
            return;
        }
        Ok((ix, fastfind_ntfs::IndexOutcome::Mft(r))) => {
            tracing::info!(%drive, enum_ms = r.enum_time.as_millis(), ioctl_ms = r.ioctl_time.as_millis(), build_ms = r.build_time.as_millis(), ioctls = r.ioctl_calls, "MFT scan");
            ix
        }
        Err(e) => {
            shared.set_status(drive, VolStatus::Failed(e.to_string()));
            return;
        }
    };
    tracing::info!(%drive, entries = ix.len(), ms = t.elapsed().as_millis(), "scanned");
    save_index(shared, dir, &ix);
    match UsnFeed::open(ix.meta()) {
        Ok(feed) => start_live(
            shared,
            tx,
            drive,
            Updater::new(ix, feed),
            dir,
            VolStatus::Live,
        ),
        Err(e) => {
            shared.note(format!(
                "{drive}: no journal, the index will not update: {e}"
            ));
            let indexed_at_unix = ix.meta().indexed_at_unix;
            shared.put_source(drive, Source::Static(Arc::new(Snapshot::from(ix))));
            shared.set_status(drive, VolStatus::Saved { indexed_at_unix });
            let _ = tx.send(Msg::DataChanged);
        }
    }
}

// ------------------------------------------------------------------ worker

fn worker_loop(shared: &Shared, rx: &Receiver<Msg>) {
    let mut current: Option<Request> = None;
    let mut data_pending = false;
    let mut last_run: Option<Instant> = None;
    loop {
        // Wait for a message; with a pending data change, wait no longer
        // than its throttle allows.
        let first = if data_pending && current.is_some() {
            let due = last_run.map_or(Duration::ZERO, |t| {
                DATA_RERUN_INTERVAL.saturating_sub(t.elapsed())
            });
            match rx.recv_timeout(due) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            }
        };
        let mut new_query = false;
        for m in first.into_iter().chain(rx.try_iter()) {
            match m {
                Msg::Query(r) => {
                    current = Some(r);
                    new_query = true;
                }
                Msg::DataChanged => data_pending = true,
                Msg::Quit => return,
            }
        }
        let Some(req) = current.as_ref() else {
            continue;
        };
        let throttled = last_run.is_some_and(|t| t.elapsed() < DATA_RERUN_INTERVAL);
        if new_query || (data_pending && !throttled) {
            data_pending = false;
            last_run = Some(Instant::now());
            run_query(shared, req);
        }
    }
}

fn run_query(shared: &Shared, req: &Request) {
    shared.cancel.store(false, Ordering::Release);
    let snaps: Vec<Arc<Snapshot>> = lock(&shared.sources)
        .iter()
        .filter(|(d, _)| req.drive.is_none_or(|want| want == *d))
        .map(|(_, s)| s.snapshot())
        .collect();
    let entries = snaps.iter().map(|s| s.live_len()).sum();
    let t = Instant::now();
    let query = match Query::parse(&req.text, req.mode, req.case) {
        Ok(q) => q,
        Err(e) => {
            let prev = shared.results.load_full();
            shared.results.store(Arc::new(ResultSet {
                request_id: req.id,
                snaps: Arc::clone(&prev.snaps),
                hits: Arc::clone(&prev.hits),
                error: Some(e.to_string()),
                elapsed: t.elapsed(),
                entries: prev.entries,
            }));
            shared.ctx.request_repaint();
            return;
        }
    };
    let vols: Vec<&Snapshot> = snaps.iter().map(|s| &**s).collect();
    let opts = SearchOptions {
        sort: req.sort,
        limit: None,
        cancel: Some(&shared.cancel),
    };
    let r = search(&vols, &query, &opts);
    if r.cancelled {
        tracing::debug!(id = req.id, "search cancelled");
        return;
    }
    let elapsed = t.elapsed();
    tracing::debug!(
        id = req.id,
        hits = r.hits.len(),
        ms = elapsed.as_secs_f64() * 1000.0,
        "search"
    );
    drop(vols);
    // Dropping the previous result (and maybe the last reference to an old
    // snapshot) happens here, not on the UI thread.
    let old = shared.results.swap(Arc::new(ResultSet {
        request_id: req.id,
        snaps: Arc::new(snaps),
        hits: Arc::new(r.hits),
        error: None,
        elapsed,
        entries,
    }));
    shared.ctx.request_repaint();
    drop(old);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for(b: &Backend, id: u64) -> Arc<ResultSet> {
        let t = Instant::now();
        loop {
            let r = b.results();
            if r.request_id >= id {
                return r;
            }
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "no result for request {id}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn worker_answers_the_latest_query_and_keeps_hits_on_errors() {
        let mut b = Backend::start(
            egui::Context::default(),
            StartMode::Synthetic(50_000),
            Instant::now(),
        );
        let t = Instant::now();
        while !b.startup_done() {
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "startup did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Reference results straight from the engine, over the snapshots
        // the worker searched.
        let expect = |snaps: &[Arc<Snapshot>], text: &str| {
            let vols: Vec<&Snapshot> = snaps.iter().map(|s| &**s).collect();
            let q = Query::parse(text, Mode::Substring, false).unwrap();
            search(&vols, &q, &SearchOptions::default()).hits
        };

        // A burst of keystrokes: only the last one has to be answered, and
        // the published result must be for it.
        let mut last = 0;
        for text in ["r", "re", "rep", "repo", "repor", "report"] {
            last = b.submit(text, Mode::Substring, false, Sort::Name, None);
        }
        let r = wait_for(&b, last);
        assert_eq!(r.request_id, last);
        assert!(r.error.is_none());
        assert_eq!(*r.hits, expect(&r.snaps, "report"));
        assert!(!r.hits.is_empty());
        let report_hits = r.hits.clone();

        // A query that does not parse keeps the previous hits and says why.
        let bad = b.submit("regex:\"(\"", Mode::Substring, false, Sort::Name, None);
        let r = wait_for(&b, bad);
        assert!(r.error.is_some());
        assert_eq!(r.hits, report_hits);

        // Path sort and an empty query (every entry).
        let all = b.submit("", Mode::Substring, false, Sort::Path, None);
        let r = wait_for(&b, all);
        assert_eq!(r.hits.len(), r.entries);
        b.shutdown();
    }
}
