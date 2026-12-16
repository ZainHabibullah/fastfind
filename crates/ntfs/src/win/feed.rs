//! The USN journal as a [`ChangeFeed`] (SPEC.md §5).

use fastfind_core::{ChangeBatch, ChangeFeed, FeedStatus, VolumeIndex, VolumeMeta};

use super::links::LinkProbe;
use super::scan::scan_volume;
use super::volume::{IoBuffer, JournalInfo, JournalRead, Volume};
use crate::error::NtfsError;
use crate::usn::{record_to_change_with, split_buffer};

/// At most this many 1 MiB journal reads per poll, so one poll stays short
/// and the live loop can publish between batches during a large catch-up.
const MAX_READS_PER_POLL: usize = 16;

/// Reads the change journal of one volume from a saved position.
pub struct UsnFeed {
    vol: Volume,
    journal_id: u64,
    next_usn: i64,
    buf: IoBuffer,
    probe: LinkProbe,
    /// Set at open when the saved position cannot be continued from.
    pending_reset: Option<String>,
}

impl UsnFeed {
    /// Opens the volume of `meta` to continue from its saved journal
    /// position. Needs elevation. If the journal was recreated or has wrapped
    /// past the saved position, the first poll reports a reset.
    pub fn open(meta: &VolumeMeta) -> Result<Self, NtfsError> {
        let vol = Volume::open(meta.drive)?;
        let j = vol.query_journal()?;
        let pending_reset = resume_check(meta, &j);
        Ok(Self {
            vol,
            journal_id: j.journal_id,
            next_usn: meta.next_usn.unwrap_or(j.next_usn),
            buf: IoBuffer::new(),
            probe: LinkProbe::new(),
            pending_reset,
        })
    }

    pub fn drive(&self) -> char {
        self.vol.drive()
    }

    /// Next USN to read.
    pub fn position(&self) -> i64 {
        self.next_usn
    }
}

/// Why a saved index cannot continue from journal `j`, or `None` if it can.
/// The journal was recreated (new id), has wrapped past the saved position,
/// or is behind it (restored volume), or the index has no position.
pub fn resume_check(meta: &VolumeMeta, j: &JournalInfo) -> Option<String> {
    match (meta.journal_id, meta.next_usn) {
        (Some(id), _) if id != j.journal_id => Some(format!(
            "journal id changed from {id:#x} to {:#x} (journal recreated)",
            j.journal_id
        )),
        (Some(_), Some(usn)) if usn < j.lowest_valid_usn => Some(format!(
            "saved position {usn} is older than the oldest journal entry {} (journal wrapped)",
            j.lowest_valid_usn
        )),
        (Some(_), Some(usn)) if usn > j.next_usn => Some(format!(
            "saved position {usn} is ahead of the journal ({})",
            j.next_usn
        )),
        (Some(_), Some(_)) => None,
        _ => Some("index has no journal position".to_string()),
    }
}

impl ChangeFeed for UsnFeed {
    type Error = NtfsError;

    fn poll(&mut self, out: &mut ChangeBatch) -> Result<FeedStatus, NtfsError> {
        if let Some(reason) = self.pending_reset.take() {
            return Ok(FeedStatus::Reset { reason });
        }
        for _ in 0..MAX_READS_PER_POLL {
            let len =
                match self
                    .vol
                    .read_journal(self.next_usn, self.journal_id, &mut self.buf)?
                {
                    JournalRead::Data { len } => len,
                    JournalRead::EntryDeleted => return Ok(FeedStatus::Reset {
                        reason:
                            "journal entries at the saved position were deleted (journal wrapped)"
                                .into(),
                    }),
                    JournalRead::Gone => {
                        return Ok(FeedStatus::Reset {
                            reason: "journal deleted or disabled".into(),
                        })
                    }
                };
            let (next, records) = split_buffer(&self.buf.bytes()[..len])?;
            let mut count = 0usize;
            for r in records {
                match r {
                    Ok(r) => {
                        let (vol, probe) = (&self.vol, &mut self.probe);
                        record_to_change_with(&r, out, |r| {
                            probe.has_name(vol, r.frn, r.parent_frn, r.name_bytes())
                        });
                        count += 1;
                    }
                    // Records after a malformed one are lost: rescan rather
                    // than silently diverge.
                    Err(e) => {
                        return Ok(FeedStatus::Reset {
                            reason: format!("malformed journal record: {e}"),
                        })
                    }
                }
            }
            let next = next as i64;
            let advanced = next != self.next_usn;
            self.next_usn = next;
            if count == 0 || !advanced {
                return Ok(FeedStatus::Ok {
                    position: next,
                    more: false,
                });
            }
        }
        Ok(FeedStatus::Ok {
            position: self.next_usn,
            more: true,
        })
    }

    fn rescan(&mut self) -> Result<VolumeIndex, NtfsError> {
        let (ix, report) = scan_volume(self.vol.drive())?;
        self.journal_id = report.journal.journal_id;
        self.next_usn = report.journal.next_usn;
        Ok(ix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastfind_core::ScanMethod;

    fn meta(journal_id: Option<u64>, next_usn: Option<i64>) -> VolumeMeta {
        VolumeMeta {
            drive: 'C',
            volume_serial: 1,
            fs_name: "NTFS".into(),
            method: ScanMethod::Mft,
            journal_id,
            next_usn,
            indexed_at_unix: 0,
        }
    }

    fn journal() -> JournalInfo {
        JournalInfo {
            journal_id: 7,
            first_usn: 1000,
            next_usn: 9000,
            lowest_valid_usn: 1000,
            max_size: 32 << 20,
        }
    }

    #[test]
    fn resume_check_detects_wrap_recreate_and_rewind() {
        let j = journal();
        assert_eq!(resume_check(&meta(Some(7), Some(1000)), &j), None);
        assert_eq!(resume_check(&meta(Some(7), Some(9000)), &j), None);
        let wrapped = resume_check(&meta(Some(7), Some(999)), &j);
        assert!(wrapped.is_some_and(|r| r.contains("wrapped")));
        let recreated = resume_check(&meta(Some(8), Some(5000)), &j);
        assert!(recreated.is_some_and(|r| r.contains("recreated")));
        let ahead = resume_check(&meta(Some(7), Some(9001)), &j);
        assert!(ahead.is_some_and(|r| r.contains("ahead")));
        assert!(resume_check(&meta(None, None), &j).is_some());
        assert!(resume_check(&meta(Some(7), None), &j).is_some());
    }
}
