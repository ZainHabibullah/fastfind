//! Opens one path the way the GUI does (`open_path`), then exits. Used to
//! check, from an ELEVATED terminal, that a file opened by an elevated
//! process starts at normal integrity:
//!
//! `cargo run -p fastfind-ntfs --example open_check -- C:\path\to\probe.cmd`
//!
//! where `probe.cmd` writes `whoami /groups` to a file.

#[cfg(windows)]
fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: open_check <absolute path>");
        std::process::exit(2);
    };
    println!("elevated: {}", fastfind_ntfs::is_elevated());
    match fastfind_ntfs::open_path(&path) {
        Ok(()) => println!("open requested: {path}"),
        Err(e) => {
            eprintln!("open failed: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(windows))]
fn main() {}
