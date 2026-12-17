//! fastfind NTFS layer: USN record parsing (portable) and the Win32 volume
//! access that feeds it (Windows only).

pub mod error;
pub mod locale;
pub mod mft;
pub mod usn;
#[cfg(windows)]
pub mod win;

pub use error::NtfsError;
pub use locale::Lang;
pub use usn::{record_to_change, record_to_change_with, NTFS_ROOT_ID};
#[cfg(windows)]
pub use win::{
    feed::{resume_check, UsnFeed},
    icons::{
        init_icon_thread, shell_icon, shell_icon_256, shell_icon_48, shell_icon_large, IconImage,
        IconSource,
    },
    indexer::{index_drive, method_label, walk_feed, IndexOutcome},
    links::{scan_links, scan_links_with, LinkProbe, LinkScanReport},
    scan::{scan_volume, ScanReport},
    shell::{
        file_attributes, open_path, quote_arg, relaunch_elevated, reveal_in_explorer, FileAttrs,
        LocalTime,
    },
    store::{index_dir, index_load_dirs, is_admin_owned_dir},
    system::{
        drive_info, fixed_drives, is_elevated, known_folder, local_app_data, process_memory,
        program_data, ui_language_id, windows_dir, DriveInfo, ProcessMemory,
    },
    volume::{IoBuffer, JournalInfo, JournalRead, NtfsData, Volume},
    walk::{walk_tree, walk_volume, WalkReport, WALK_ROOT_ID},
    watch::ChangeWatcher,
};
