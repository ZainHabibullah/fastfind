//! Keeping a volume current from a change feed (SPEC.md §5).
//!
//! [`Updater`] owns the base, the mutable delta and the feed; it is used
//! directly for a one-shot catch-up (CLI `search`) and by [`LiveVolume`],
//! which runs it on a background thread and publishes snapshots through
//! `arc-swap` so readers never block.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use crate::compact::compact;
use crate::delta::{ChangeBatch, Delta};
use crate::error::CoreError;
use crate::index::VolumeIndex;
use crate::persist;
use crate::snapshot::Snapshot;

/// Result of one [`ChangeFeed::poll`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedStatus {
    /// Changes up to `position` were appended. `more` = more are ready now.
    Ok { position: i64, more: bool },
    /// The feed cannot continue from its position (journal wrapped, deleted
    /// or recreated): the volume must be rescanned.
    Reset { reason: String },
}

/// A source of changes for one volume (the USN journal on NTFS).
pub trait ChangeFeed: Send {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Appends the changes available now (or a bounded batch of them) to
    /// `out`. Must not block for long.
    fn poll(&mut self, out: &mut ChangeBatch) -> Result<FeedStatus, Self::Error>;

    /// Rebuilds the volume from scratch after a [`FeedStatus::Reset`]. The
    /// feed continues from the returned index's `meta().next_usn`.
    fn rescan(&mut self) -> Result<VolumeIndex, Self::Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum LiveError<E: std::error::Error + 'static> {
    #[error("change feed: {0}")]
    Feed(#[source] E),
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Timings of the live loop. Defaults follow SPEC.md §5 and §6.
#[derive(Clone, Debug)]
pub struct LivePolicy {
    /// How often the feed is polled.
    pub poll_interval: Duration,
    /// Compact when the delta reaches this size.
    pub compact_size: usize,
    /// Compact a non-empty delta after this long without changes.
    pub compact_idle: Duration,
    /// Save at most this often while changes keep arriving.
    pub save_interval: Duration,
    /// Where to save (on this interval and on stop). `None` = never save.
    pub save_path: Option<PathBuf>,
}

impl Default for LivePolicy {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(250),
            compact_size: 50_000,
            compact_idle: Duration::from_secs(60),
            save_interval: Duration::from_secs(600),
            save_path: None,
        }
    }
}

/// What one [`Updater::update`] did.
#[derive(Clone, Copy, Debug, Default)]
pub struct UpdateStats {
    /// Records read from the feed.
    pub records: usize,
    /// Records that changed the index.
    pub applied: usize,
    pub polls: usize,
    /// A reset forced a full rescan.
    pub rescanned: bool,
}

/// Base + delta + feed for one volume. Not shared: snapshots are.
pub struct Updater<F: ChangeFeed> {
    feed: F,
    base: Arc<VolumeIndex>,
    delta: Delta,
    position: Option<i64>,
    generation: u64,
    dirty: bool,
    last_change: Option<Instant>,
}

impl<F: ChangeFeed> Updater<F> {
    /// Starts from `base`, whose `meta().next_usn` must be where `feed`
    /// continues from.
    pub fn new(base: VolumeIndex, feed: F) -> Self {
        Self::from_shared(Arc::new(base), feed)
    }

    /// Like [`Updater::new`] for a base that snapshots already share (for
    /// example one that was searchable before the journal was opened).
    pub fn from_shared(base: Arc<VolumeIndex>, feed: F) -> Self {
        let position = base.meta().next_usn;
        let delta = Delta::new(&base);
        Self {
            feed,
            base,
            delta,
            position,
            generation: 0,
            dirty: false,
            last_change: None,
        }
    }

    pub fn base(&self) -> &Arc<VolumeIndex> {
        &self.base
    }

    pub fn delta(&self) -> &Delta {
        &self.delta
    }

    pub fn position(&self) -> Option<i64> {
        self.position
    }

    /// True if there are changes not yet saved.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Reads and applies everything the feed has now.
    pub fn update(&mut self, batch: &mut ChangeBatch) -> Result<UpdateStats, LiveError<F::Error>> {
        let mut st = UpdateStats::default();
        loop {
            batch.clear();
            st.polls += 1;
            match self.feed.poll(batch).map_err(LiveError::Feed)? {
                FeedStatus::Ok { position, more } => {
                    st.records += batch.len();
                    st.applied += self.delta.apply(&self.base, batch)?;
                    self.position = Some(position);
                    if !more {
                        break;
                    }
                }
                FeedStatus::Reset { reason } => {
                    tracing::info!(drive = %self.base.meta().drive, %reason, "change feed reset; rescanning volume");
                    let ix = self.feed.rescan().map_err(LiveError::Feed)?;
                    self.position = ix.meta().next_usn;
                    self.delta = Delta::new(&ix);
                    self.base = Arc::new(ix);
                    self.generation += 1;
                    self.dirty = true;
                    st.rescanned = true;
                }
            }
        }
        if st.applied > 0 {
            self.generation += 1;
            self.dirty = true;
            self.last_change = Some(Instant::now());
        }
        Ok(st)
    }

    /// The current state as an immutable snapshot (clones the delta, which
    /// is small; the base is shared).
    pub fn snapshot(&self) -> Snapshot {
        Snapshot::with_delta(
            Arc::clone(&self.base),
            Arc::new(self.delta.clone()),
            self.generation,
            self.position,
        )
    }

    /// True if the policy says the delta should be merged into the base.
    pub fn should_compact(&self, policy: &LivePolicy) -> bool {
        let size = self.delta.size();
        size >= policy.compact_size
            || (size > 0
                && self
                    .last_change
                    .is_some_and(|t| t.elapsed() >= policy.compact_idle))
    }

    /// Merges the delta into a new base. No-op if the delta is empty.
    pub fn compact(&mut self) -> Result<(), CoreError> {
        if self.delta.size() == 0 {
            return Ok(());
        }
        let t = Instant::now();
        let size = self.delta.size();
        let ix = compact(&self.snapshot())?;
        self.delta = Delta::new(&ix);
        self.base = Arc::new(ix);
        self.generation += 1;
        tracing::debug!(drive = %self.base.meta().drive, size, ms = t.elapsed().as_secs_f64() * 1e3, "compacted");
        Ok(())
    }

    /// Compacts, then writes the index with the current journal position.
    pub fn save(&mut self, path: &std::path::Path) -> Result<(), CoreError> {
        self.compact()?;
        let mut meta = self.base.meta().clone();
        meta.next_usn = self.position;
        persist::save_with_meta(&self.base, &meta, path)?;
        self.dirty = false;
        Ok(())
    }
}

/// Counters shared by the live thread.
#[derive(Clone, Debug, Default)]
pub struct LiveStatus {
    pub records: u64,
    pub applied: u64,
    pub publishes: u64,
    pub compactions: u64,
    pub saves: u64,
    pub rescans: u64,
    pub last_error: Option<String>,
}

/// An [`Updater`] running on its own thread. Dropping it stops the thread
/// (and saves, if the policy has a save path).
pub struct LiveVolume {
    current: Arc<ArcSwap<Snapshot>>,
    status: Arc<Mutex<LiveStatus>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl LiveVolume {
    /// Publishes `up`'s current state and starts polling. `on_publish` runs
    /// on the live thread after each new snapshot is published.
    pub fn start<F, P>(mut up: Updater<F>, policy: LivePolicy, on_publish: P) -> Self
    where
        F: ChangeFeed + 'static,
        P: Fn(&Arc<Snapshot>) + Send + 'static,
    {
        let current = Arc::new(ArcSwap::from_pointee(up.snapshot()));
        let status = Arc::new(Mutex::new(LiveStatus::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (cur, st, stp) = (Arc::clone(&current), Arc::clone(&status), Arc::clone(&stop));
        let drive = up.base().meta().drive;
        let thread = std::thread::Builder::new()
            .name(format!("fastfind-live-{drive}"))
            .spawn(move || run(&mut up, &policy, &cur, &st, &stp, &on_publish));
        let thread = match thread {
            Ok(t) => Some(t),
            Err(e) => {
                lock(&status).last_error = Some(format!("cannot start live thread: {e}"));
                None
            }
        };
        Self {
            current,
            status,
            stop,
            thread,
        }
    }

    /// The latest published snapshot. Never blocks.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.current.load_full()
    }

    pub fn status(&self) -> LiveStatus {
        lock(&self.status).clone()
    }

    /// Stops the thread, waits for it (including the final save) and
    /// returns its result.
    pub fn stop(mut self) -> Result<(), String> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Relaxed);
        match self.thread.take() {
            Some(t) => {
                t.thread().unpark();
                t.join().map_err(|_| "live thread panicked".to_string())?
            }
            None => Ok(()),
        }
    }
}

impl Drop for LiveVolume {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            tracing::warn!(error = %e, "live volume stopped with an error");
        }
    }
}

fn lock(m: &Mutex<LiveStatus>) -> std::sync::MutexGuard<'_, LiveStatus> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn run<F: ChangeFeed, P: Fn(&Arc<Snapshot>)>(
    up: &mut Updater<F>,
    policy: &LivePolicy,
    current: &ArcSwap<Snapshot>,
    status: &Mutex<LiveStatus>,
    stop: &AtomicBool,
    on_publish: &P,
) -> Result<(), String> {
    let mut batch = ChangeBatch::new();
    let mut last_save = Instant::now();
    let publish = |up: &Updater<F>| {
        let s = Arc::new(up.snapshot());
        current.store(Arc::clone(&s));
        lock(status).publishes += 1;
        on_publish(&s);
    };
    while !stop.load(Ordering::Relaxed) {
        match up.update(&mut batch) {
            Ok(s) => {
                {
                    let mut st = lock(status);
                    st.records += s.records as u64;
                    st.applied += s.applied as u64;
                    st.rescans += u64::from(s.rescanned);
                }
                if s.applied > 0 || s.rescanned {
                    publish(up);
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "live update failed; retrying");
                lock(status).last_error = Some(e.to_string());
                std::thread::park_timeout(Duration::from_secs(5));
                continue;
            }
        }
        if up.should_compact(policy) {
            match up.compact() {
                Ok(()) => {
                    lock(status).compactions += 1;
                    publish(up);
                }
                Err(e) => lock(status).last_error = Some(e.to_string()),
            }
        }
        if let Some(path) = &policy.save_path {
            if up.is_dirty() && last_save.elapsed() >= policy.save_interval {
                match up.save(path) {
                    Ok(()) => {
                        lock(status).saves += 1;
                        publish(up);
                    }
                    Err(e) => lock(status).last_error = Some(e.to_string()),
                }
                last_save = Instant::now();
            }
        }
        std::thread::park_timeout(policy.poll_interval);
    }
    // Final catch-up and save.
    if let Err(e) = up.update(&mut batch) {
        tracing::warn!(error = %e, "final update failed");
    }
    if let Some(path) = &policy.save_path {
        if up.is_dirty() {
            up.save(path).map_err(|e| e.to_string())?;
            lock(status).saves += 1;
        }
    }
    Ok(())
}
