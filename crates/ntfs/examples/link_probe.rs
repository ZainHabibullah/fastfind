//! Times the hard-link scan of the given drives with 1, 2, 4 and 8 threads.
//! Run from an ELEVATED terminal: `cargo run -p fastfind-ntfs --release --example link_probe -- C G`.
//! Read-only.

#[cfg(windows)]
fn main() -> Result<(), fastfind_ntfs::NtfsError> {
    for arg in std::env::args().skip(1) {
        let Some(drive) = arg.chars().next() else {
            continue;
        };
        for threads in [8, 4, 2, 1, 8] {
            let (_, report) = fastfind_ntfs::scan_links_with(drive, threads)?;
            println!(
                "{drive}: {} threads: {} records, {} names, {:.2} s",
                report.threads,
                report.records,
                report.names,
                report.time.as_secs_f64()
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {}
