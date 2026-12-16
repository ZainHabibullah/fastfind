//! Full MFT scan of one volume into a [`VolumeIndex`] (SPEC.md §3).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fastfind_core::{BuildStats, IndexBuilder, ScanMethod, VolumeIndex, VolumeMeta};

use super::links::{scan_links, LinkScanReport};
use super::system::drive_info;
use super::volume::{IoBuffer, JournalInfo, Volume};
use crate::error::NtfsError;
use crate::usn::{split_buffer, ExtendFixup, NTFS_ROOT_ID};

/// Timings and counters of one scan.
#[derive(Clone, Debug)]
pub struct ScanReport {
    pub drive: char,
    pub enum_time: Duration,
    /// Part of `enum_time` spent inside `FSCTL_ENUM_USN_DATA` (the rest is parsing).
    pub ioctl_time: Duration,
    pub build_time: Duration,
    pub ioctl_calls: usize,
    pub bytes_read: usize,
    pub skipped_records: usize,
    pub build: BuildStats,
    pub journal: JournalInfo,
    /// The hard-link scan that ran alongside, or why it failed (the index is
    /// then built without additional link names).
    pub links: Result<LinkScanReport, String>,
}

/// Enumerates the MFT of `drive` with `FSCTL_ENUM_USN_DATA` and builds its index.
pub fn scan_volume(drive: char) -> Result<(VolumeIndex, ScanReport), NtfsError> {
    let info = drive_info(drive)?;
    if !info.fs_name.eq_ignore_ascii_case("NTFS") {
        return Err(NtfsError::NotNtfs {
            drive: info.letter,
            fs: info.fs_name,
        });
    }
    let vol = Volume::open(info.letter)?;
    let journal = vol.query_journal()?;
    tracing::debug!(drive = %info.letter, ?journal, "journal");

    let t0 = Instant::now();
    let mut builder = IndexBuilder::with_capacity(NTFS_ROOT_ID, 1 << 20);
    let mut buf = IoBuffer::new();
    let mut start = 0u64;
    let (mut calls, mut bytes, mut skipped) = (0usize, 0usize, 0usize);
    let mut ioctl_time = Duration::ZERO;
    let mut extend = ExtendFixup::default();
    loop {
        let ti = Instant::now();
        let got = vol.enum_usn_data(start, &mut buf)?;
        ioctl_time += ti.elapsed();
        let Some(len) = got else { break };
        calls += 1;
        if calls % 32 == 0 {
            tracing::debug!(drive = %info.letter, calls, ms = t0.elapsed().as_millis(), ioctl_ms = ioctl_time.as_millis(), "MFT scan progress");
        }
        bytes += len;
        let (next, mut records) = split_buffer(&buf.bytes()[..len])?;
        for r in records.by_ref() {
            let r = r?;
            extend.observe(&r);
            builder.push(r.frn, r.parent_frn, r.name_units(), r.entry_flags())?;
        }
        skipped += records.skipped();
        if next == start || len <= 8 {
            break;
        }
        start = next;
    }
    extend.finish(&mut builder)?;
    let enum_time = t0.elapsed();
    // Hard-link names, read after the enumeration: run alongside it, the two
    // slowed each other down (measured, SPEC.md §19).
    let links = match scan_links(info.letter) {
        Ok((names, report)) => {
            for (id, parent, name) in names.iter() {
                builder.push_link(id, parent, name)?;
            }
            Ok(report)
        }
        Err(e) => Err(e.to_string()),
    };
    if let Err(why) = &links {
        tracing::warn!(drive = %info.letter, %why, "hard-link scan failed; files with several hard links are listed under one name");
    }

    let t1 = Instant::now();
    let meta = VolumeMeta {
        drive: info.letter,
        volume_serial: info.serial,
        fs_name: info.fs_name,
        method: ScanMethod::Mft,
        journal_id: Some(journal.journal_id),
        next_usn: Some(journal.next_usn),
        indexed_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    let (index, build) = builder.finish(meta)?;
    let build_time = t1.elapsed();
    Ok((
        index,
        ScanReport {
            drive: info.letter,
            enum_time,
            ioctl_time,
            build_time,
            ioctl_calls: calls,
            bytes_read: bytes,
            skipped_records: skipped,
            build,
            journal,
            links,
        },
    ))
}
