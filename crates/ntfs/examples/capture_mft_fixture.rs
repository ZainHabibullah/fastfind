//! Dev tool: captures the raw MFT record of a file with three hard links that
//! it creates in a new temp directory, so the record parser is tested on
//! genuine NTFS output. Writes only inside that temp directory (deleted
//! afterwards) and to the fixture file; the record holds no other file's name.
//!
//! Run from an ELEVATED terminal:
//! `cargo run -p fastfind-ntfs --example capture_mft_fixture -- tests/fixtures`

#[cfg(not(windows))]
fn main() {
    eprintln!("capture_mft_fixture only runs on Windows");
}

#[cfg(windows)]
fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use fastfind_ntfs::{scan_links, Volume};

    let out_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "tests/fixtures".into());
    let tmp = tempfile::tempdir()?;
    let first = tmp.path().join("ffcap_link_a.txt");
    std::fs::write(&first, b"fastfind fixture")?;
    std::fs::hard_link(&first, tmp.path().join("ffcap_link_b.txt"))?;
    std::fs::create_dir(tmp.path().join("sub"))?;
    std::fs::hard_link(&first, tmp.path().join("sub").join("ffcap_link_c.txt"))?;

    let full = std::fs::canonicalize(tmp.path())?.display().to_string();
    let drive = full
        .trim_start_matches(r"\\?\")
        .chars()
        .next()
        .ok_or("temp path has no drive letter")?;
    let (names, report) = scan_links(drive)?;
    let wanted: Vec<u16> = "ffcap_link_b.txt".encode_utf16().collect();
    // Newest first: an older run's leftovers cannot be picked by mistake.
    let id = names
        .iter()
        .filter(|(_, _, name)| *name == wanted.as_slice())
        .map(|(id, _, _)| id)
        .last()
        .ok_or("the linked file was not found by the link scan")?;
    let mut record = Vec::new();
    let got = Volume::open(drive)?.file_record(id, &mut record)?;
    if got != id & 0x0000_FFFF_FFFF_FFFF {
        return Err("the file's record is no longer in use".into());
    }
    let path = std::path::Path::new(&out_dir).join("mft_record_hardlink.bin");
    std::fs::write(&path, &record)?;
    println!(
        "wrote {} ({} bytes) from record {:#x}; link scan saw {} names in {:.2} s",
        path.display(),
        record.len(),
        id,
        report.names,
        report.time.as_secs_f64()
    );
    Ok(())
}
