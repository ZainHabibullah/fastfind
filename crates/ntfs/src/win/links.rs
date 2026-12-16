//! Finds the names of hard-linked files by asking NTFS for every file record
//! (SPEC.md §19). Read-only: `FSCTL_GET_NTFS_FILE_RECORD` on a volume handle
//! opened with `GENERIC_READ`.
//!
//! The records come from the file system's own cache, which the
//! `FSCTL_ENUM_USN_DATA` scan running alongside fills. Reading the MFT
//! straight from the volume was measured first and rejected: it bypasses
//! that cache (81 s for the 1.4 GiB MFT of the dev machine's C:).

use std::time::{Duration, Instant};

use super::volume::Volume;
use crate::error::NtfsError;
use crate::mft::{self, Fixups, LinkNames};

/// File records are 1 KiB or 4 KiB on every NTFS version; anything else
/// means the volume data cannot be trusted.
const RECORD_SIZES: std::ops::RangeInclusive<u32> = 512..=4096;
/// Threads used for one volume, at most.
const MAX_THREADS: usize = 8;
/// Below this many records one thread is enough.
const MIN_RECORDS_PER_THREAD: u64 = 50_000;

/// Counters and timings of one link scan.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinkScanReport {
    /// In-use file records looked at.
    pub records: u64,
    /// Names collected (including the one name the index already has).
    pub names: usize,
    pub threads: usize,
    pub time: Duration,
}

/// Collects link names from the in-use records numbered `lo..hi`, walking
/// down from `hi`: the ioctl answers a request for a free record with the
/// nearest in-use record below it, which skips free stretches in one call.
fn scan_range(drive: char, lo: u64, hi: u64) -> Result<(LinkNames, u64), NtfsError> {
    let vol = Volume::open(drive)?;
    let mut names = LinkNames::default();
    let mut record = Vec::with_capacity(4096);
    let mut seen = 0u64;
    let mut next = hi;
    while next > lo {
        let got = vol.file_record(next - 1, &mut record)?;
        if got < lo || got >= next {
            // Below this range (another thread's), or not below the request,
            // which would never terminate.
            break;
        }
        if mft::collect_link_names(&mut record, got, Fixups::Maybe, &mut names) {
            seen += 1;
        }
        next = got;
    }
    Ok((names, seen))
}

/// Looks at every MFT record of `drive` and returns the names of files that
/// have (or may have) more than one hard link. Needs elevation.
pub fn scan_links(drive: char) -> Result<(LinkNames, LinkScanReport), NtfsError> {
    scan_links_with(drive, MAX_THREADS)
}

/// [`scan_links`] on at most `max_threads` threads (for measurements).
pub fn scan_links_with(
    drive: char,
    max_threads: usize,
) -> Result<(LinkNames, LinkScanReport), NtfsError> {
    let t0 = Instant::now();
    let data = Volume::open(drive)?.ntfs_data()?;
    if !RECORD_SIZES.contains(&data.bytes_per_record) {
        return Err(NtfsError::Protocol(format!(
            "implausible NTFS file record size {}",
            data.bytes_per_record
        )));
    }
    let total = data.mft_valid_bytes / u64::from(data.bytes_per_record);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(max_threads.max(1))
        .min((total / MIN_RECORDS_PER_THREAD).max(1) as usize);
    let per = total.div_ceil(threads as u64).max(1);
    let parts: Vec<Result<(LinkNames, u64), NtfsError>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads as u64)
            .map(|i| {
                let (lo, hi) = (i * per, ((i + 1) * per).min(total));
                s.spawn(move || scan_range(drive, lo, hi))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    Err(NtfsError::Protocol("link scan thread panicked".into()))
                })
            })
            .collect()
    });
    let mut names = LinkNames::default();
    let mut report = LinkScanReport {
        threads,
        ..LinkScanReport::default()
    };
    for part in parts {
        let (part, seen) = part?;
        names.append(&part);
        report.records += seen;
    }
    report.names = names.len();
    report.time = t0.elapsed();
    if names.dropped() > 0 {
        tracing::warn!(%drive, dropped = names.dropped(), "hard-link names over the limit were dropped");
    }
    Ok((names, report))
}

/// Answers "does file `frn` currently have the name `name` in directory
/// `parent_frn`?" from the file's MFT record, for journal records that say a
/// hard link changed without saying whether it was added or removed.
pub struct LinkProbe {
    record: Vec<u8>,
}

impl LinkProbe {
    pub fn new() -> Self {
        Self { record: Vec::new() }
    }

    /// `Some(true)`: the name exists. `Some(false)`: it does not (or the file
    /// is gone). `None`: unknown (the file's names continue in other records,
    /// or the record could not be read).
    pub fn has_name(
        &mut self,
        vol: &Volume,
        frn: u64,
        parent_frn: u64,
        name_utf16le: &[u8],
    ) -> Option<bool> {
        const RECORD: u64 = 0x0000_FFFF_FFFF_FFFF;
        match vol.file_record(frn, &mut self.record) {
            Ok(got) if got == frn & RECORD => {}
            // That record is free: the file is gone.
            Ok(_) => return Some(false),
            Err(e) => {
                tracing::debug!(error = %e, "file record lookup failed");
                return None;
            }
        }
        let header = mft::prepare(&mut self.record, Fixups::Maybe).ok()?;
        if !header.in_use || header.seq != (frn >> 48) as u16 {
            return Some(false);
        }
        mft::has_name(&self.record, &header, parent_frn & RECORD, name_utf16le)
    }
}

impl Default for LinkProbe {
    fn default() -> Self {
        Self::new()
    }
}
