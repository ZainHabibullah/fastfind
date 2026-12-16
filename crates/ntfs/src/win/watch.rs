//! "Something changed" signal for walked volumes, from
//! `ReadDirectoryChangesW` on the volume root (SPEC.md §9).
//!
//! Walked volumes have no file ids to apply individual changes to, so the
//! notifications are not parsed: any name change under the root sets a flag,
//! and the volume's rescan feed decides when to rescan. The root is opened
//! with `FILE_LIST_DIRECTORY` only (read access).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT, WIN32_ERROR};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};

use crate::error::NtfsError;

/// How often the watcher thread checks whether it should stop.
const STOP_CHECK_MS: u32 = 250;
/// Notification buffer; its content is not read, only its completion.
const BUF_BYTES: usize = 16 * 1024;

/// Owns a Win32 handle and closes it once.
struct Owned(HANDLE);

// SAFETY: a kernel handle value may be used and closed from any thread.
unsafe impl Send for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by a successful Create* call and is
        // closed exactly once, here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Watches a folder tree; sets `changed` whenever a file or folder under it
/// is created, deleted or renamed. Stops when dropped.
pub struct ChangeWatcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ChangeWatcher {
    /// Starts watching `root` (e.g. `D:\`). Fails if the folder cannot be
    /// opened for listing.
    pub fn start(root: &str, changed: Arc<AtomicBool>) -> Result<Self, NtfsError> {
        let dir = open_dir(root)?;
        // SAFETY: default security, manual-reset, initially unsignalled,
        // unnamed event.
        let event = unsafe { CreateEventW(None, true, false, None) }
            .map(Owned)
            .map_err(|source| NtfsError::Win32 {
                op: "CreateEventW",
                source,
            })?;
        let stop = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&stop);
        let name = format!("fastfind-watch-{}", root.chars().next().unwrap_or('?'));
        let thread = std::thread::Builder::new()
            .name(name)
            .spawn(move || watch_loop(&dir, &event, &changed, &st))
            .map_err(|e| NtfsError::Protocol(format!("cannot start watcher thread: {e}")))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for ChangeWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn open_dir(root: &str) -> Result<Owned, NtfsError> {
    let path = HSTRING::from(root);
    // SAFETY: `path` is a NUL-terminated wide string; FILE_LIST_DIRECTORY is
    // read-only access; BACKUP_SEMANTICS is required to open a directory.
    unsafe {
        CreateFileW(
            &path,
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map(Owned)
    .map_err(|source| NtfsError::Win32 {
        op: "CreateFileW (watch)",
        source,
    })
}

fn watch_loop(dir: &Owned, event: &Owned, changed: &AtomicBool, stop: &AtomicBool) {
    // The buffer and OVERLAPPED live on this frame, which does not return
    // while a read is pending (see the cancel path), so the kernel never
    // writes to freed memory. u32 elements give the DWORD alignment the API
    // requires.
    let mut buf = vec![0u32; BUF_BYTES / 4];
    let mut ov = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    // The kernel writes to the OVERLAPPED while a read is pending, so it is
    // only ever touched through this one raw pointer, never a reference.
    let ovp: *mut OVERLAPPED = &mut ov;
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
    while !stop.load(Ordering::Acquire) {
        // SAFETY: `dir` is an open directory handle with FILE_LIST_DIRECTORY
        // opened for overlapped I/O; `buf` and `ov` stay alive and unmoved
        // until the read completes or is cancelled and waited for below.
        let issued = unsafe {
            ReadDirectoryChangesW(
                dir.0,
                buf.as_mut_ptr().cast(),
                (buf.len() * 4) as u32,
                true,
                filter,
                None,
                Some(ovp),
                None,
            )
        };
        if let Err(e) = issued {
            tracing::warn!(error = %e, "ReadDirectoryChangesW failed; change watching stopped");
            return;
        }
        loop {
            let mut n = 0u32;
            // SAFETY: `ov` is the OVERLAPPED of the read issued above.
            match unsafe { GetOverlappedResultEx(dir.0, ovp, &mut n, STOP_CHECK_MS, false) } {
                Ok(()) => {
                    // n == 0 means the buffer overflowed: still a change.
                    changed.store(true, Ordering::Release);
                    break;
                }
                Err(e) if e.code() == WIN32_ERROR(WAIT_TIMEOUT.0).to_hresult() => {
                    if stop.load(Ordering::Acquire) {
                        // SAFETY: cancels only our pending read on `dir`;
                        // then wait for it to finish so `buf`/`ov` can be
                        // freed.
                        unsafe {
                            let _ = CancelIoEx(dir.0, Some(ovp));
                            let _ = GetOverlappedResult(dir.0, ovp, &mut n, true);
                        }
                        return;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "change watch failed; change watching stopped");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn watcher_flags_a_new_file_and_stops() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("sub"))?;
        let changed = Arc::new(AtomicBool::new(false));
        let w = ChangeWatcher::start(&dir.path().to_string_lossy(), Arc::clone(&changed))?;
        std::thread::sleep(Duration::from_millis(100));
        assert!(!changed.load(Ordering::Acquire));
        std::fs::write(dir.path().join("sub").join("new.txt"), b"x")?;
        let t = Instant::now();
        while !changed.load(Ordering::Acquire) {
            assert!(t.elapsed() < Duration::from_secs(5), "no change seen");
            std::thread::sleep(Duration::from_millis(10));
        }
        let t = Instant::now();
        drop(w);
        // Normally under 0.3 s; the bound is loose so a stalled machine does not fail it.
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "watcher did not stop"
        );
        Ok(())
    }
}
