//! Picks the indexing method per drive (SPEC.md §9, §11): the MFT fast
//! path for NTFS when elevated, the directory walk otherwise.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use fastfind_core::{RescanFeed, RescanPolicy, ScanMethod, VolumeIndex, VolumeMeta};

use super::scan::{scan_volume, ScanReport};
use super::system::drive_info;
use super::walk::{walk_volume, WalkReport};
use super::watch::ChangeWatcher;
use crate::error::NtfsError;

/// How a drive was indexed.
#[derive(Clone, Debug)]
pub enum IndexOutcome {
    Mft(ScanReport),
    /// Walked, and why the MFT fast path was not used.
    Walk {
        report: WalkReport,
        why: String,
    },
}

/// Indexes `drive` with the best method available.
pub fn index_drive(drive: char, elevated: bool) -> Result<(VolumeIndex, IndexOutcome), NtfsError> {
    let info = drive_info(drive)?;
    let why = if !info.fs_name.eq_ignore_ascii_case("NTFS") {
        format!("{} has no MFT", info.fs_name)
    } else if !elevated {
        "not elevated".to_string()
    } else {
        match scan_volume(info.letter) {
            Ok((ix, report)) => return Ok((ix, IndexOutcome::Mft(report))),
            Err(NtfsError::JournalNotActive(_)) => {
                "no USN journal (fastfind does not create one)".to_string()
            }
            Err(e) => format!("MFT scan failed: {e}"),
        }
    };
    tracing::info!(drive = %info.letter, %why, "walking the directory tree");
    let (ix, report) = walk_volume(info.letter)?;
    Ok((ix, IndexOutcome::Walk { report, why }))
}

/// Short description of how a saved index was built, e.g. `MFT` or
/// `walk (not elevated)`.
pub fn method_label(meta: &VolumeMeta, elevated: bool) -> String {
    match meta.method {
        ScanMethod::Mft => "MFT".to_string(),
        ScanMethod::Walk => {
            let why = if !meta.fs_name.eq_ignore_ascii_case("NTFS") {
                format!("{} has no MFT", meta.fs_name)
            } else if !elevated {
                "not elevated".to_string()
            } else {
                "no USN journal, or the MFT scan failed".to_string()
            };
            format!("walk ({why})")
        }
    }
}

/// Change feed for a walked drive: rescans after the root watcher reports a
/// change, spaced by [`RescanPolicy`]. If the watcher cannot start, the feed
/// rescans every 30 minutes instead. Keep the returned watcher alive as long
/// as the feed is used.
pub fn walk_feed(
    drive: char,
    last_scan_took: Duration,
) -> (
    RescanFeed<impl FnMut() -> Result<VolumeIndex, NtfsError> + Send>,
    Option<ChangeWatcher>,
) {
    let changed = Arc::new(AtomicBool::new(false));
    let root = format!("{}:\\", drive.to_ascii_uppercase());
    let watcher = match ChangeWatcher::start(&root, Arc::clone(&changed)) {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::warn!(%drive, error = %e, "no change notifications; rescanning every 30 min");
            None
        }
    };
    let policy = RescanPolicy {
        max_interval: watcher.is_none().then_some(Duration::from_secs(30 * 60)),
        ..RescanPolicy::default()
    };
    let scan = move || walk_volume(drive).map(|(ix, _)| ix);
    (
        RescanFeed::new(scan, changed, policy, last_scan_took),
        watcher,
    )
}
