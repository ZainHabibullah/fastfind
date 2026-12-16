//! Error type for the NTFS crate.

use thiserror::Error;

use crate::usn::ParseError;

#[derive(Debug, Error)]
pub enum NtfsError {
    #[cfg(windows)]
    #[error("{op} failed: {source}")]
    Win32 {
        op: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("access denied opening volume {0}: — the NTFS fast path needs an elevated (Administrator) process")]
    AccessDenied(char),
    #[error("volume {0}: has no active USN journal")]
    JournalNotActive(char),
    #[error("volume {drive}: is {fs}, not NTFS")]
    NotNtfs { drive: char, fs: String },
    #[error("unexpected ioctl result: {0}")]
    Protocol(String),
    #[error("malformed USN data: {0}")]
    Parse(#[from] ParseError),
    #[error(transparent)]
    Core(#[from] fastfind_core::CoreError),
}
