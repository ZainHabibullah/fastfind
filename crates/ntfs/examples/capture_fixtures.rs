//! Dev tool: captures real `FSCTL_ENUM_USN_DATA` and `FSCTL_READ_USN_JOURNAL`
//! bytes for a small tree it creates in `%TEMP%`, so parser tests run on
//! genuine kernel output instead of hand-encoded records.
//!
//! This is NOT part of the shipped CLI (which never writes files). It writes
//! only inside its own new temp directory, deletes it afterwards, and keeps
//! only records belonging to that directory, so no other file names on the
//! machine end up in the fixtures.
//!
//! Run from an ELEVATED terminal:
//! `cargo run -p fastfind-ntfs --example capture_fixtures -- tests/fixtures`

#[cfg(not(windows))]
fn main() {
    eprintln!("capture_fixtures only runs on Windows");
}

#[cfg(windows)]
fn main() {
    if let Err(e) = imp::run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod imp {
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::fs;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    use fastfind_ntfs::usn::{reason, split_buffer};
    use fastfind_ntfs::{is_elevated, IoBuffer, JournalRead, Volume};

    type Res<T> = Result<T, Box<dyn std::error::Error>>;

    fn units(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// The tree as it should exist at the end: (relative path in UTF-16, is_dir).
    fn expected(names: &Names) -> Vec<(Vec<u16>, bool)> {
        let sep = u16::from(b'\\');
        let join = |a: &str, b: &[u16]| {
            let mut v = units(a);
            v.push(sep);
            v.extend_from_slice(b);
            v
        };
        vec![
            (units("hello.txt"), false),
            (units("Ünïcödé 文件.md"), false),
            (names.surrogate.clone(), false),
            (units(&names.long), false),
            (units("sub"), true),
            (join("sub", &units("nested.txt")), false),
            (join("sub", &units("deeper")), true),
            (join("sub\\deeper", &units("a.rs")), false),
            (units("renamed.txt"), false),
            (join("sub", &units("moved.txt")), false),
        ]
    }

    struct Names {
        surrogate: Vec<u16>,
        long: String,
    }

    fn make_tree(root: &Path, names: &Names) -> Res<()> {
        fs::create_dir(root)?;
        fs::write(root.join("hello.txt"), b"hello")?;
        fs::write(root.join("Ünïcödé 文件.md"), b"x")?;
        fs::write(root.join(OsString::from_wide(&names.surrogate)), b"x")?;
        fs::write(root.join(&names.long), b"x")?;
        fs::create_dir_all(root.join("sub").join("deeper"))?;
        fs::write(root.join("sub").join("nested.txt"), b"x")?;
        fs::write(
            root.join("sub").join("deeper").join("a.rs"),
            b"fn main() {}",
        )?;
        fs::write(root.join("to_rename.txt"), b"x")?;
        fs::rename(root.join("to_rename.txt"), root.join("renamed.txt"))?;
        fs::write(root.join("moved.txt"), b"x")?;
        fs::rename(root.join("moved.txt"), root.join("sub").join("moved.txt"))?;
        fs::write(root.join("deleted.txt"), b"x")?;
        fs::remove_file(root.join("deleted.txt"))?;
        Ok(())
    }

    fn write_fixture(path: &Path, lead: u64, records: &[Vec<u8>]) -> Res<()> {
        let mut out = lead.to_le_bytes().to_vec();
        for r in records {
            out.extend_from_slice(r);
        }
        fs::write(path, out)?;
        Ok(())
    }

    fn json_units(v: &[u16]) -> String {
        let parts: Vec<String> = v.iter().map(|u| u.to_string()).collect();
        format!("[{}]", parts.join(","))
    }

    pub fn run() -> Res<()> {
        let out_dir = PathBuf::from(
            std::env::args()
                .nth(1)
                .unwrap_or_else(|| "tests/fixtures".into()),
        );
        if !is_elevated() {
            return Err("run this from an elevated (Administrator) terminal".into());
        }
        let temp = std::env::temp_dir();
        let drive = temp
            .to_str()
            .and_then(|s| s.chars().next())
            .ok_or("cannot determine the temp drive")?;
        let root_name = format!("fastfind_fixture_{}", std::process::id());
        let root = temp.join(&root_name);
        let names = Names {
            surrogate: [units("bad_"), vec![0xD800], units(".txt")].concat(),
            long: format!("long_{}", "x".repeat(250)),
        };

        let vol = Volume::open(drive)?;
        let j0 = vol.query_journal()?;
        let tree = make_tree(&root, &names);
        let j1 = vol.query_journal();
        let mut buf = IoBuffer::new();

        // --- Enumerate the MFT, keep records changed since j0 ---------------
        let mut candidates: Vec<(u64, u64, String, Vec<u8>)> = Vec::new();
        let enum_result: Res<()> = (|| {
            tree?;
            let mut start = 0u64;
            while let Some(len) = vol.enum_usn_data(start, &mut buf)? {
                let (next, recs) = split_buffer(&buf.bytes()[..len])?;
                for r in recs {
                    let r = r?;
                    if r.usn >= j0.next_usn {
                        candidates.push((r.frn, r.parent_frn, r.name_lossy(), r.raw().to_vec()));
                    }
                }
                if next == start || len <= 8 {
                    break;
                }
                start = next;
            }
            Ok(())
        })();
        // Always clean up our own temp tree, even after an error.
        let cleanup = fs::remove_dir_all(&root);
        enum_result?;
        cleanup?;
        let j1 = j1?;

        let root_frn = candidates
            .iter()
            .find(|c| c.2 == root_name)
            .map(|c| c.0)
            .ok_or("fixture root not found in MFT enumeration")?;
        let mut set: HashSet<u64> = HashSet::from([root_frn]);
        loop {
            let before = set.len();
            for c in &candidates {
                if set.contains(&c.1) {
                    set.insert(c.0);
                }
            }
            if set.len() == before {
                break;
            }
        }
        let enum_records: Vec<Vec<u8>> = candidates
            .iter()
            .filter(|c| set.contains(&c.0))
            .map(|c| c.3.clone())
            .collect();

        // --- Read the journal between j0 and j1 ------------------------------
        let mut journal_records: Vec<Vec<u8>> = Vec::new();
        let mut usn = j0.next_usn;
        let mut last_lead = 0u64;
        while usn < j1.next_usn {
            let len = match vol.read_journal(usn, j0.journal_id, &mut buf)? {
                JournalRead::Data { len } => len,
                JournalRead::EntryDeleted => return Err("journal wrapped during capture".into()),
                JournalRead::Gone => return Err("journal deleted during capture".into()),
            };
            let (next, recs) = split_buffer(&buf.bytes()[..len])?;
            last_lead = next;
            for r in recs {
                let r = r?;
                if r.frn == root_frn || set.contains(&r.parent_frn) || set.contains(&r.frn) {
                    set.insert(r.frn);
                    journal_records.push(r.raw().to_vec());
                }
            }
            if next as i64 <= usn {
                break;
            }
            usn = next as i64;
        }

        fs::create_dir_all(&out_dir)?;
        write_fixture(&out_dir.join("enum_usn_data.bin"), 0, &enum_records)?;
        write_fixture(
            &out_dir.join("read_usn_journal.bin"),
            last_lead,
            &journal_records,
        )?;

        let entries: Vec<String> = expected(&names)
            .iter()
            .map(|(p, d)| format!("    {{\"path_utf16\": {}, \"dir\": {d}}}", json_units(p)))
            .collect();
        let json = format!(
            "{{\n  \"root_name\": \"{root_name}\",\n  \"root_frn\": {root_frn},\n  \"entries\": [\n{}\n  ],\n  \"reasons\": {{\"create\": {}, \"delete\": {}, \"rename_old\": {}, \"rename_new\": {}}}\n}}\n",
            entries.join(",\n"),
            reason::FILE_CREATE,
            reason::FILE_DELETE,
            reason::RENAME_OLD_NAME,
            reason::RENAME_NEW_NAME
        );
        fs::write(out_dir.join("expected.json"), json)?;
        println!(
            "captured {} enum records and {} journal records from {}: (journal {:#x}) into {}",
            enum_records.len(),
            journal_records.len(),
            drive,
            j0.journal_id,
            out_dir.display()
        );
        Ok(())
    }
}
