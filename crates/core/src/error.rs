//! Library error type.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("index too large: {0}")]
    TooLarge(&'static str),
    #[error("invalid index file: {0}")]
    Format(String),
    #[error("index format version {found} is not supported (expected {expected})")]
    Version { found: u32, expected: u32 },
    #[error("metadata encoding: {0}")]
    Json(#[from] serde_json::Error),
}
