//! A change feed for volumes without a change journal (SPEC.md §9): it
//! asks for a full rescan when a watcher has seen a change, at a rate that
//! scales with how long a scan takes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::delta::ChangeBatch;
use crate::index::VolumeIndex;
use crate::live::{ChangeFeed, FeedStatus};

/// When a [`RescanFeed`] rescans.
#[derive(Clone, Copy, Debug)]
pub struct RescanPolicy {
    /// Never rescan more often than this...
    pub min_interval: Duration,
    /// ...or than this many times the last scan's duration, so a slow walk
    /// does not keep the disk busy.
    pub scan_time_factor: u32,
    /// Rescan after this long even with no change seen (for a volume whose
    /// watcher could not start). `None`: only on changes.
    pub max_interval: Option<Duration>,
}

impl Default for RescanPolicy {
    fn default() -> Self {
        Self {
            min_interval: Duration::from_secs(30),
            scan_time_factor: 10,
            max_interval: None,
        }
    }
}

/// Reports [`FeedStatus::Reset`] when the volume should be walked again.
pub struct RescanFeed<S> {
    scan: S,
    changed: Arc<AtomicBool>,
    policy: RescanPolicy,
    last_scan: Instant,
    last_scan_took: Duration,
}

impl<S, E> RescanFeed<S>
where
    S: FnMut() -> Result<VolumeIndex, E> + Send,
    E: std::error::Error + Send + Sync + 'static,
{
    /// `scan` rebuilds the volume; `changed` is set by a watcher when
    /// something under the volume changed. `last_scan_took` is how long the
    /// scan that produced the current index took.
    pub fn new(
        scan: S,
        changed: Arc<AtomicBool>,
        policy: RescanPolicy,
        last_scan_took: Duration,
    ) -> Self {
        Self {
            scan,
            changed,
            policy,
            last_scan: Instant::now(),
            last_scan_took,
        }
    }

    /// Time that must pass after a scan before the next one.
    pub fn spacing(&self) -> Duration {
        self.policy
            .min_interval
            .max(self.last_scan_took * self.policy.scan_time_factor)
    }
}

impl<S, E> ChangeFeed for RescanFeed<S>
where
    S: FnMut() -> Result<VolumeIndex, E> + Send,
    E: std::error::Error + Send + Sync + 'static,
{
    type Error = E;

    fn poll(&mut self, _out: &mut ChangeBatch) -> Result<FeedStatus, E> {
        let since = self.last_scan.elapsed();
        let overdue = self.policy.max_interval.is_some_and(|m| since >= m);
        if since >= self.spacing() && (self.changed.load(Ordering::Acquire) || overdue) {
            return Ok(FeedStatus::Reset {
                reason: if overdue {
                    "periodic rescan (no change notifications)".into()
                } else {
                    "files changed; rescanning (no change journal)".into()
                },
            });
        }
        Ok(FeedStatus::Ok {
            position: 0,
            more: false,
        })
    }

    fn rescan(&mut self) -> Result<VolumeIndex, E> {
        // Cleared before scanning: a change during the scan triggers the
        // next one.
        self.changed.store(false, Ordering::Release);
        let t = Instant::now();
        let r = (self.scan)();
        self.last_scan = Instant::now();
        self.last_scan_took = t.elapsed();
        r
    }
}
