//! Read-only volume handle and the USN ioctls (SPEC.md §3, §5).

use windows::core::HSTRING;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_JOURNAL_DELETE_IN_PROGRESS,
    ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE, GENERIC_READ, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA,
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V1,
    NTFS_FILE_RECORD_INPUT_BUFFER, READ_USN_JOURNAL_DATA_V1, USN_JOURNAL_DATA_V0,
};
use windows::Win32::System::IO::DeviceIoControl;

use crate::error::NtfsError;

/// Size of the ioctl output buffer (SPEC: 1 MiB).
pub const IO_BUFFER_BYTES: usize = 1 << 20;

/// An 8-byte-aligned ioctl output buffer.
pub struct IoBuffer(Vec<u64>);

impl IoBuffer {
    pub fn new() -> Self {
        Self(vec![0u64; IO_BUFFER_BYTES / 8])
    }
    pub fn bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.0)
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        bytemuck::cast_slice_mut(&mut self.0)
    }
}

impl Default for IoBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// State of a volume's USN change journal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalInfo {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
    pub max_size: u64,
}

/// Outcome of one journal read.
pub enum JournalRead {
    /// `len` bytes of records were written to the buffer (including the
    /// leading 8-byte next USN).
    Data { len: usize },
    /// The requested USN is older than the journal keeps: full re-index needed.
    EntryDeleted,
    /// The journal is being deleted or is no longer active.
    Gone,
}

/// Sizes reported by `FSCTL_GET_NTFS_VOLUME_DATA`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NtfsData {
    pub bytes_per_cluster: u32,
    pub bytes_per_record: u32,
    /// Bytes of the MFT that hold initialized records.
    pub mft_valid_bytes: u64,
}

/// A read-only handle to `\\.\X:`. Closed on drop.
pub struct Volume {
    handle: HANDLE,
    drive: char,
}

// SAFETY: a volume HANDLE is a kernel object reference with no thread
// affinity; synchronous DeviceIoControl on it is safe from any thread.
unsafe impl Send for Volume {}

impl Volume {
    /// Opens the volume for reading. Requires elevation on NTFS.
    pub fn open(drive: char) -> Result<Self, NtfsError> {
        let drive = drive.to_ascii_uppercase();
        let path = HSTRING::from(format!(r"\\.\{drive}:"));
        // SAFETY: `path` is a valid NUL-terminated wide string for the call's
        // duration; no security attributes or template handle are passed.
        // Access is GENERIC_READ only (the tool is read-only).
        let handle = unsafe {
            CreateFileW(
                &path,
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        };
        match handle {
            Ok(handle) => Ok(Self { handle, drive }),
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                Err(NtfsError::AccessDenied(drive))
            }
            Err(source) => Err(NtfsError::Win32 {
                op: "open volume",
                source,
            }),
        }
    }

    pub fn drive(&self) -> char {
        self.drive
    }

    /// Synchronous `DeviceIoControl` with a typed input struct. Returns the
    /// number of bytes written to `out`.
    fn ioctl<I: Copy>(
        &self,
        code: u32,
        input: Option<&I>,
        out: &mut [u8],
    ) -> windows::core::Result<usize> {
        let mut returned = 0u32;
        let (in_ptr, in_len) = match input {
            Some(i) => (
                Some(i as *const I as *const core::ffi::c_void),
                std::mem::size_of::<I>() as u32,
            ),
            None => (None, 0),
        };
        let out_len = u32::try_from(out.len()).unwrap_or(u32::MAX);
        // SAFETY: `self.handle` is an open volume handle owned by `self`.
        // `in_ptr` points to a live `I` of `in_len` bytes and `out` is a live,
        // exclusively borrowed buffer of at least `out_len` bytes. No
        // OVERLAPPED is passed, so the call completes before returning and
        // neither buffer is used afterwards by the kernel.
        unsafe {
            DeviceIoControl(
                self.handle,
                code,
                in_ptr,
                in_len,
                Some(out.as_mut_ptr().cast()),
                out_len,
                Some(&mut returned),
                None,
            )?;
        }
        Ok((returned as usize).min(out.len()))
    }

    /// `FSCTL_QUERY_USN_JOURNAL`.
    pub fn query_journal(&self) -> Result<JournalInfo, NtfsError> {
        let mut out = [0u64; std::mem::size_of::<USN_JOURNAL_DATA_V0>().div_ceil(8) + 8];
        let bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut out);
        match self.ioctl::<()>(FSCTL_QUERY_USN_JOURNAL, None, bytes) {
            Ok(n) if n >= 56 => {
                let rd = |at: usize| {
                    let mut a = [0u8; 8];
                    a.copy_from_slice(&bytes[at..at + 8]);
                    u64::from_le_bytes(a)
                };
                Ok(JournalInfo {
                    journal_id: rd(0),
                    first_usn: rd(8) as i64,
                    next_usn: rd(16) as i64,
                    lowest_valid_usn: rd(24) as i64,
                    max_size: rd(40),
                })
            }
            Ok(n) => Err(NtfsError::Protocol(format!(
                "USN journal query returned {n} bytes"
            ))),
            Err(e) if e.code() == ERROR_JOURNAL_NOT_ACTIVE.to_hresult() => {
                Err(NtfsError::JournalNotActive(self.drive))
            }
            Err(source) => Err(NtfsError::Win32 {
                op: "FSCTL_QUERY_USN_JOURNAL",
                source,
            }),
        }
    }

    /// One `FSCTL_ENUM_USN_DATA` call starting at `start_frn`. Returns the
    /// number of bytes written, or `None` at the end of the MFT.
    pub fn enum_usn_data(
        &self,
        start_frn: u64,
        buf: &mut IoBuffer,
    ) -> Result<Option<usize>, NtfsError> {
        let input = MFT_ENUM_DATA_V1 {
            StartFileReferenceNumber: start_frn,
            LowUsn: 0,
            // Include records changed during the scan; journal catch-up from
            // the saved NextUsn replays them idempotently.
            HighUsn: i64::MAX,
            MinMajorVersion: 2,
            MaxMajorVersion: 3,
        };
        match self.ioctl(FSCTL_ENUM_USN_DATA, Some(&input), buf.bytes_mut()) {
            Ok(n) => Ok(Some(n)),
            Err(e) if e.code() == ERROR_HANDLE_EOF.to_hresult() => Ok(None),
            Err(source) => Err(NtfsError::Win32 {
                op: "FSCTL_ENUM_USN_DATA",
                source,
            }),
        }
    }

    /// `FSCTL_GET_NTFS_VOLUME_DATA`: cluster and file-record sizes and the
    /// length of the MFT.
    pub fn ntfs_data(&self) -> Result<NtfsData, NtfsError> {
        let mut out = [0u64; 16];
        let bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut out);
        let n = self
            .ioctl::<()>(FSCTL_GET_NTFS_VOLUME_DATA, None, bytes)
            .map_err(|source| NtfsError::Win32 {
                op: "FSCTL_GET_NTFS_VOLUME_DATA",
                source,
            })?;
        if n < 96 {
            return Err(NtfsError::Protocol(format!(
                "NTFS volume data returned {n} bytes"
            )));
        }
        let u32_at = |at: usize| {
            let mut a = [0u8; 4];
            a.copy_from_slice(&bytes[at..at + 4]);
            u32::from_le_bytes(a)
        };
        let u64_at = |at: usize| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(a)
        };
        Ok(NtfsData {
            bytes_per_cluster: u32_at(44),
            bytes_per_record: u32_at(48),
            mft_valid_bytes: u64_at(56),
        })
    }

    /// `FSCTL_GET_NTFS_FILE_RECORD`: copies into `out` the in-use file record
    /// numbered `record`, or if that one is free the nearest in-use record
    /// below it, and returns the number of the record copied.
    pub fn file_record(&self, record: u64, out: &mut Vec<u8>) -> Result<u64, NtfsError> {
        const RECORD: u64 = 0x0000_FFFF_FFFF_FFFF;
        let input = NTFS_FILE_RECORD_INPUT_BUFFER {
            FileReferenceNumber: (record & RECORD) as i64,
        };
        // 12-byte header, then a record of at most 4 KiB.
        let mut raw = [0u64; (12 + 4096usize).div_ceil(8)];
        let bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut raw);
        let n = self
            .ioctl(FSCTL_GET_NTFS_FILE_RECORD, Some(&input), bytes)
            .map_err(|source| NtfsError::Win32 {
                op: "FSCTL_GET_NTFS_FILE_RECORD",
                source,
            })?;
        if n < 12 {
            return Err(NtfsError::Protocol(format!(
                "file record ioctl returned {n} bytes"
            )));
        }
        let mut id = [0u8; 8];
        id.copy_from_slice(&bytes[..8]);
        let mut len = [0u8; 4];
        len.copy_from_slice(&bytes[8..12]);
        let len = u32::from_le_bytes(len) as usize;
        let body = bytes
            .get(12..12 + len)
            .filter(|_| 12 + len <= n)
            .ok_or_else(|| NtfsError::Protocol("file record longer than the buffer".into()))?;
        out.clear();
        out.extend_from_slice(body);
        Ok(u64::from_le_bytes(id) & RECORD)
    }

    /// One non-blocking `FSCTL_READ_USN_JOURNAL` call from `start_usn`.
    pub fn read_journal(
        &self,
        start_usn: i64,
        journal_id: u64,
        buf: &mut IoBuffer,
    ) -> Result<JournalRead, NtfsError> {
        let input = READ_USN_JOURNAL_DATA_V1 {
            StartUsn: start_usn,
            ReasonMask: u32::MAX,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_id,
            MinMajorVersion: 2,
            MaxMajorVersion: 3,
        };
        match self.ioctl(FSCTL_READ_USN_JOURNAL, Some(&input), buf.bytes_mut()) {
            Ok(len) => Ok(JournalRead::Data { len }),
            Err(e) if e.code() == ERROR_JOURNAL_ENTRY_DELETED.to_hresult() => {
                Ok(JournalRead::EntryDeleted)
            }
            Err(e)
                if e.code() == ERROR_JOURNAL_DELETE_IN_PROGRESS.to_hresult()
                    || e.code() == ERROR_JOURNAL_NOT_ACTIVE.to_hresult() =>
            {
                Ok(JournalRead::Gone)
            }
            Err(source) => Err(NtfsError::Win32 {
                op: "FSCTL_READ_USN_JOURNAL",
                source,
            }),
        }
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        // SAFETY: `handle` was returned by CreateFileW, is owned exclusively
        // by this value and is closed exactly once here.
        if let Err(e) = unsafe { CloseHandle(self.handle) } {
            tracing::warn!(drive = %self.drive, error = %e, "CloseHandle failed");
        }
    }
}
