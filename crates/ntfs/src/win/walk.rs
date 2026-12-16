//! Fallback indexer: a parallel directory walk (SPEC.md §9).
//!
//! Used when the MFT fast path is not available: not elevated, a file
//! system other than NTFS, an NTFS volume without a USN journal (we never
//! create one, D5), or a failed MFT scan. It only sees what the user can
//! list. `FindFirstFileExW` with `FIND_FIRST_EX_LARGE_FETCH` lists each
//! folder into one reusable-size buffer, so there is no per-entry
//! allocation; folders are listed in parallel one tree level at a time.
//!
//! Junctions, symbolic links and volume mount points (name-surrogate
//! reparse points) are indexed but not descended into, so nothing is
//! listed twice and other volumes are not walked. Other reparse points,
//! such as OneDrive placeholders, are descended into.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fastfind_core::{flags, IndexBuilder, ScanMethod, VolumeIndex, VolumeMeta};
use rayon::prelude::*;
use windows::core::HSTRING;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};

use super::system::drive_info;
use crate::error::NtfsError;
use crate::usn::attr;

/// File id of the walk root. Walked entries get synthetic ids counting up
/// from here (sequence number 0): a walk has no stable file ids.
pub const WALK_ROOT_ID: u64 = 1;

/// Bit 29 of a reparse tag: the reparse point names another file or folder
/// (junction, symbolic link, mount point).
const REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;

/// Counters of one walk.
#[derive(Clone, Copy, Debug, Default)]
pub struct WalkReport {
    pub elapsed: Duration,
    pub dirs: usize,
    pub files: usize,
    /// Folders that could not be listed (mostly access denied).
    pub unreadable_dirs: usize,
    /// Junctions, symbolic links and mount points not descended into.
    pub links_not_followed: usize,
}

/// One listed folder: names in one UTF-16 arena.
#[derive(Default)]
struct Listing {
    names: Vec<u16>,
    /// (offset into `names`, length, attributes, reparse tag)
    items: Vec<(u32, u16, u32, u32)>,
}

/// Owns a find handle and closes it once.
struct FindHandle(HANDLE);

impl Drop for FindHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful FindFirstFileExW and is
        // closed exactly once, here.
        let _ = unsafe { FindClose(self.0) };
    }
}

/// Lists folder `dir` (a wide path without trailing separator, e.g. `C:`
/// or `C:\Users`) into `out`, skipping `.` and `..`.
fn list_dir(dir: &[u16], out: &mut Listing) -> Result<(), NtfsError> {
    let mut pattern: Vec<u16> = Vec::with_capacity(dir.len() + 7);
    pattern.extend(r"\\?\".encode_utf16());
    pattern.extend_from_slice(dir);
    pattern.extend(r"\*".encode_utf16());
    let pattern = HSTRING::from_wide(&pattern);
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is a NUL-terminated wide string that outlives the
    // call; for FindExInfoBasic the out-buffer must be a WIN32_FIND_DATAW,
    // which `data` is; no search filter is passed.
    let first = unsafe {
        FindFirstFileExW(
            &pattern,
            FindExInfoBasic,
            (&mut data as *mut WIN32_FIND_DATAW).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let handle = match first {
        Ok(h) => FindHandle(h),
        Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(()),
        Err(source) => {
            return Err(NtfsError::Win32 {
                op: "FindFirstFileExW",
                source,
            })
        }
    };
    loop {
        let len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let name = &data.cFileName[..len];
        let dot = u16::from(b'.');
        if name != [dot] && name != [dot, dot] {
            let off = u32::try_from(out.names.len())
                .map_err(|_| NtfsError::Protocol("folder listing over 4 GiB".into()))?;
            out.names.extend_from_slice(name);
            // MAX_PATH bounds `len`, so it fits in u16.
            out.items
                .push((off, len as u16, data.dwFileAttributes, data.dwReserved0));
        }
        // SAFETY: `handle` is an open find handle; `data` is a live
        // WIN32_FIND_DATAW.
        match unsafe { FindNextFileW(handle.0, &mut data) } {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_NO_MORE_FILES.to_hresult() => return Ok(()),
            Err(source) => {
                return Err(NtfsError::Win32 {
                    op: "FindNextFileW",
                    source,
                })
            }
        }
    }
}

fn entry_flags(a: u32) -> u8 {
    let mut f = 0;
    if a & attr::DIRECTORY != 0 {
        f |= flags::DIR;
    }
    if a & attr::HIDDEN != 0 {
        f |= flags::HIDDEN;
    }
    if a & attr::SYSTEM != 0 {
        f |= flags::SYSTEM;
    }
    if a & attr::REPARSE_POINT != 0 {
        f |= flags::REPARSE;
    }
    f
}

/// Walks the tree under `root` (a folder path such as `C:` or
/// `C:\Users\me\tmp`, no trailing separator) into an index whose paths are
/// shown under `meta.drive`. Entries directly in `root` become children of
/// the index root.
pub fn walk_tree(root: &str, meta: VolumeMeta) -> Result<(VolumeIndex, WalkReport), NtfsError> {
    let t = Instant::now();
    let mut report = WalkReport::default();
    let mut builder = IndexBuilder::with_capacity(WALK_ROOT_ID, 1 << 16);
    let mut next_id = WALK_ROOT_ID + 1;
    let root: Vec<u16> = root.trim_end_matches('\\').encode_utf16().collect();
    let mut frontier: Vec<(u64, Vec<u16>)> = vec![(WALK_ROOT_ID, root)];
    // A pool per walk: listing a hard disk blocks threads on seeks, and in a
    // shared pool that starved walks of other drives (measured: an SSD walk
    // took 472 s next to three walks on one HDD, 7.3 s warm).
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("fastfind-walk-{i}"))
        .build();
    while !frontier.is_empty() {
        let list_all = || -> Vec<Result<Listing, NtfsError>> {
            frontier
                .par_iter()
                .map(|(_, dir)| {
                    let mut l = Listing::default();
                    list_dir(dir, &mut l).map(|()| l)
                })
                .collect()
        };
        let listings = match &pool {
            Ok(p) => p.install(list_all),
            Err(_) => list_all(),
        };
        let mut next = Vec::new();
        for ((parent, dir), listing) in frontier.iter().zip(listings) {
            let l = match listing {
                Ok(l) => l,
                Err(e) => {
                    tracing::debug!(dir = %String::from_utf16_lossy(dir), error = %e, "folder not listed");
                    report.unreadable_dirs += 1;
                    continue;
                }
            };
            for &(off, len, attrs, tag) in &l.items {
                let id = next_id;
                next_id += 1;
                let name = &l.names[off as usize..off as usize + usize::from(len)];
                builder.push(id, *parent, name.iter().copied(), entry_flags(attrs))?;
                if attrs & attr::DIRECTORY == 0 {
                    report.files += 1;
                    continue;
                }
                report.dirs += 1;
                if attrs & attr::REPARSE_POINT != 0 && tag & REPARSE_TAG_NAME_SURROGATE != 0 {
                    report.links_not_followed += 1;
                    continue;
                }
                let mut child = Vec::with_capacity(dir.len() + 1 + name.len());
                child.extend_from_slice(dir);
                child.push(u16::from(b'\\'));
                child.extend_from_slice(name);
                next.push((id, child));
            }
        }
        frontier = next;
    }
    let (ix, _) = builder.finish(meta)?;
    report.elapsed = t.elapsed();
    Ok((ix, report))
}

/// Walks the whole of drive `drive` (fallback indexer).
pub fn walk_volume(drive: char) -> Result<(VolumeIndex, WalkReport), NtfsError> {
    let info = drive_info(drive)?;
    let meta = VolumeMeta {
        drive: info.letter,
        volume_serial: info.serial,
        fs_name: info.fs_name,
        method: ScanMethod::Walk,
        journal_id: None,
        next_usn: None,
        indexed_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    walk_tree(&format!("{}:", info.letter), meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastfind_core::Snapshot;

    fn meta() -> VolumeMeta {
        VolumeMeta {
            drive: 'T',
            volume_serial: 1,
            fs_name: "NTFS".into(),
            method: ScanMethod::Walk,
            journal_id: None,
            next_usn: None,
            indexed_at_unix: 0,
        }
    }

    #[test]
    fn walk_lists_the_tree_and_does_not_follow_junctions() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        std::fs::create_dir_all(root.join("a").join("deep"))?;
        std::fs::write(root.join("a").join("deep").join("x.txt"), b"x")?;
        std::fs::write(root.join("top ünï.txt"), b"y")?;
        std::fs::create_dir(root.join("empty"))?;
        // A junction back to `a`: listed, but `x.txt` must appear only once.
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.join("link"))
            .arg(root.join("a"))
            .stdout(std::process::Stdio::null())
            .status()?;
        assert!(status.success(), "mklink /J failed");

        let (ix, report) = walk_tree(&root.to_string_lossy(), meta())?;
        let snap = Snapshot::from(ix);
        let mut paths: Vec<String> = (1..snap.id_bound())
            .filter(|&i| snap.contains(i))
            .map(|i| snap.path(i))
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                r"T:\a",
                r"T:\a\deep",
                r"T:\a\deep\x.txt",
                r"T:\empty",
                r"T:\link",
                r"T:\top ünï.txt",
            ]
        );
        assert_eq!(report.links_not_followed, 1);
        assert_eq!(report.files, 2);
        assert_eq!(report.dirs, 4);
        assert_eq!(report.unreadable_dirs, 0);
        Ok(())
    }

    #[test]
    fn missing_root_counts_as_unreadable() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (ix, report) = walk_tree(&dir.path().join("nope").to_string_lossy(), meta())?;
        assert_eq!(ix.len(), 1);
        assert_eq!(report.unreadable_dirs, 1);
        Ok(())
    }
}
