//! fastfind core: platform-agnostic name index, search and persistence.
#![forbid(unsafe_code)]

pub mod builder;
pub mod compact;
pub mod delta;
pub mod engine;
pub mod error;
pub mod index;
pub mod live;
pub mod paths;
pub mod persist;
pub mod query;
pub mod rescan;
pub mod search;
pub mod snapshot;
pub mod synth;
pub mod text;

pub use builder::{BuildStats, IndexBuilder};
pub use delta::{Change, ChangeBatch, ChangeKind, Delta};
pub use engine::{search, Hit, SearchOptions, SearchResult, Sort};
pub use error::CoreError;
pub use index::{flags, Entry, MemoryBreakdown, ScanMethod, VolumeIndex, VolumeMeta};
pub use live::{ChangeFeed, FeedStatus, LivePolicy, LiveVolume, Updater};
pub use query::{Mode, Query, QueryError};
pub use rescan::{RescanFeed, RescanPolicy};
pub use snapshot::Snapshot;
