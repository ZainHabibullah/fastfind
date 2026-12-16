//! fastfind setup (SPEC.md §18): one exe that holds both programs. Its
//! manifest asks for administrator rights, so the Windows prompt names this
//! program. It installs to `Program Files\fastfind` (writable by
//! administrators only, which the elevation model relies on), adds a Start
//! menu shortcut and an "Apps & features" entry, then opens fastfind as the
//! normal user. Run as `uninstall.exe --uninstall` from the install folder,
//! it removes what it installed and fastfind's saved indexes and settings.
//!
//! This crate is the one exception to the project's read-only rule:
//! it writes only the install folder, the shortcut and the registry entry,
//! and deletes only those and fastfind's own data folders.
//!
//! `--quiet` shows no message boxes and does not open the app; the exit code
//! (0 or 1) reports the result.

#![cfg_attr(not(test), windows_subsystem = "windows")]

#[cfg(windows)]
mod strings;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn main() {
    std::process::exit(win::main());
}

#[cfg(not(windows))]
fn main() {
    eprintln!("fastfind setup only runs on Windows");
    std::process::exit(1);
}
