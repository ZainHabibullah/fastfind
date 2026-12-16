//! Drives, volume info, elevation, known folders, process memory.

use std::path::PathBuf;

use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_Windows, SHGetKnownFolderPath,
    KNOWN_FOLDER_FLAG,
};

use crate::error::NtfsError;

/// `DRIVE_FIXED` from WinBase.h.
const DRIVE_FIXED: u32 = 3;

/// A drive letter with its file system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriveInfo {
    pub letter: char,
    /// Volume label ("" when the drive has none).
    pub label: String,
    pub fs_name: String,
    pub serial: u32,
    pub fixed: bool,
}

fn root_path(letter: char) -> HSTRING {
    HSTRING::from(format!("{}:\\", letter.to_ascii_uppercase()))
}

/// File system name and serial number of `X:\`.
pub fn drive_info(letter: char) -> Result<DriveInfo, NtfsError> {
    let root = root_path(letter);
    let mut serial = 0u32;
    let mut fs = [0u16; 64];
    let mut name = [0u16; 64];
    // SAFETY: `root` is a valid NUL-terminated wide string; `name`, `serial`
    // and `fs` are live local buffers whose lengths are passed by the wrapper.
    unsafe {
        GetVolumeInformationW(
            &root,
            Some(&mut name),
            Some(&mut serial),
            None,
            None,
            Some(&mut fs),
        )
    }
    .map_err(|source| NtfsError::Win32 {
        op: "GetVolumeInformationW",
        source,
    })?;
    let end = fs.iter().position(|&c| c == 0).unwrap_or(fs.len());
    // SAFETY: `root` is a valid NUL-terminated wide string.
    let fixed = unsafe { GetDriveTypeW(&root) } == DRIVE_FIXED;
    Ok(DriveInfo {
        letter: letter.to_ascii_uppercase(),
        label: String::from_utf16_lossy(
            &name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())],
        ),
        fs_name: String::from_utf16_lossy(&fs[..end]),
        serial,
        fixed,
    })
}

/// All fixed drives with a readable file system, in letter order.
pub fn fixed_drives() -> Vec<DriveInfo> {
    // SAFETY: no arguments; returns a bitmask.
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| char::from(b'A' + i))
        .filter_map(|l| match drive_info(l) {
            Ok(d) if d.fixed => Some(d),
            Ok(_) => None,
            Err(e) => {
                tracing::debug!(drive = %l, error = %e, "skipping drive");
                None
            }
        })
        .collect()
}

/// True if this process runs with an elevated (admin) token.
pub fn is_elevated() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no close;
    // `token` is a live out-parameter.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    // SAFETY: `token` is a valid token handle opened with TOKEN_QUERY;
    // `elevation` is a live TOKEN_ELEVATION and its exact size is passed.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    }
    .is_ok();
    // SAFETY: `token` was opened above and is closed exactly once.
    let _ = unsafe { CloseHandle(token) };
    ok && elevation.TokenIsElevated != 0
}

/// A known folder (`FOLDERID_*`), from the shell rather than an environment variable.
pub fn known_folder(id: &windows::core::GUID) -> Result<PathBuf, NtfsError> {
    // SAFETY: `id` is a valid GUID; no token is passed.
    let p = unsafe { SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None) }.map_err(|source| {
        NtfsError::Win32 {
            op: "SHGetKnownFolderPath",
            source,
        }
    })?;
    // SAFETY: on success `p` is a valid NUL-terminated wide string allocated
    // by the shell; we copy it before freeing.
    let s = unsafe { p.to_string() };
    // SAFETY: `p` was allocated with CoTaskMemAlloc by SHGetKnownFolderPath
    // and is freed exactly once.
    unsafe { CoTaskMemFree(Some(p.0 as *const core::ffi::c_void)) };
    let s = s.map_err(|e| NtfsError::Protocol(format!("folder path is not valid UTF-16: {e}")))?;
    Ok(PathBuf::from(s))
}

/// `%LOCALAPPDATA%` via `SHGetKnownFolderPath`.
pub fn local_app_data() -> Result<PathBuf, NtfsError> {
    known_folder(&FOLDERID_LocalAppData)
}

/// The Windows directory (`C:\Windows`), from the shell rather than an
/// environment variable.
pub fn windows_dir() -> Result<PathBuf, NtfsError> {
    known_folder(&FOLDERID_Windows)
}

/// `%ProgramData%` (`C:\ProgramData`), from the shell.
pub fn program_data() -> Result<PathBuf, NtfsError> {
    known_folder(&FOLDERID_ProgramData)
}

/// The language id (`LANGID`) of the Windows display language of this user.
pub fn ui_language_id() -> u16 {
    // SAFETY: no arguments; the call only reads the user's setting.
    unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() }
}

/// Process memory usage in bytes.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessMemory {
    pub working_set: usize,
    pub peak_working_set: usize,
    pub private_bytes: usize,
}

pub fn process_memory() -> ProcessMemory {
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: pseudo-handle of the current process; `c` is a live struct
    // whose size is passed in `cb`.
    match unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } {
        Ok(()) => ProcessMemory {
            working_set: c.WorkingSetSize,
            peak_working_set: c.PeakWorkingSetSize,
            private_bytes: c.PagefileUsage,
        },
        Err(_) => ProcessMemory::default(),
    }
}
