//! Parser and path-reconstruction tests on real USN bytes captured with
//! `examples/capture_fixtures.rs` (see tests/fixtures/).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code

use std::collections::BTreeSet;
use std::path::PathBuf;

use fastfind_core::index::{NONE, ROOT};
use fastfind_core::{text, IndexBuilder, ScanMethod, VolumeIndex, VolumeMeta};
use fastfind_ntfs::usn::{reason, split_buffer, UsnRecord};
use fastfind_ntfs::NTFS_ROOT_ID;
use serde::Deserialize;

#[derive(Deserialize)]
struct Expected {
    root_name: String,
    root_frn: u64,
    entries: Vec<ExpectedEntry>,
}

#[derive(Deserialize)]
struct ExpectedEntry {
    path_utf16: Vec<u16>,
    dir: bool,
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn read(name: &str) -> Vec<u8> {
    let p = fixtures().join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("missing fixture {}: {e}", p.display()))
}

fn expected() -> Expected {
    serde_json::from_slice(&read("expected.json")).unwrap()
}

fn records(buf: &[u8]) -> Vec<UsnRecord<'_>> {
    let (_, it) = split_buffer(buf).unwrap();
    it.collect::<Result<Vec<_>, _>>().unwrap()
}

fn build(buf: &[u8]) -> VolumeIndex {
    let mut b = IndexBuilder::new(NTFS_ROOT_ID);
    for r in records(buf) {
        b.push(r.frn, r.parent_frn, r.name_units(), r.entry_flags())
            .unwrap();
    }
    let meta = VolumeMeta {
        drive: 'C',
        volume_serial: 0,
        fs_name: "NTFS".into(),
        method: ScanMethod::Mft,
        journal_id: None,
        next_usn: None,
        indexed_at_unix: 0,
    };
    b.finish(meta).unwrap().0
}

/// Path of `idx` relative to the entry `top`, as WTF-8 bytes joined by `\`.
fn relative(ix: &VolumeIndex, idx: u32, top: u32) -> Option<Vec<u8>> {
    let mut parts = Vec::new();
    let mut cur = idx;
    while cur != top {
        if cur == NONE || cur == ROOT || parts.len() > 64 {
            return None;
        }
        parts.push(ix.name(cur).to_vec());
        cur = ix.entry(cur).parent;
    }
    parts.reverse();
    Some(parts.join(&b'\\'))
}

#[test]
fn enum_fixture_parses_and_rebuilds_expected_tree() {
    let exp = expected();
    let buf = read("enum_usn_data.bin");
    let recs = records(&buf);
    assert!(recs
        .iter()
        .all(|r| r.major_version == 2 || r.major_version == 3));
    assert!(
        recs.iter().any(|r| r.frn == exp.root_frn),
        "root dir record present"
    );

    let ix = build(&buf);
    let top = (1..ix.len() as u32)
        .find(|&i| ix.name(i) == exp.root_name.as_bytes())
        .expect("fixture root in index");

    let got: BTreeSet<(Vec<u8>, bool)> = (1..ix.len() as u32)
        .filter(|&i| i != top)
        .filter_map(|i| relative(&ix, i, top).map(|p| (p, ix.entry(i).is_dir())))
        .collect();
    let want: BTreeSet<(Vec<u8>, bool)> = exp
        .entries
        .iter()
        .map(|e| {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            text::push_utf16(e.path_utf16.iter().copied(), &mut a, &mut b);
            (a, e.dir)
        })
        .collect();
    assert_eq!(got, want);
}

#[test]
fn enum_fixture_flags_unpaired_surrogate_name() {
    let ix = build(&read("enum_usn_data.bin"));
    let lossy: Vec<String> = (1..ix.len() as u32)
        .filter(|&i| ix.entry(i).flags & fastfind_core::flags::LOSSY_NAME != 0)
        .map(|i| text::display(ix.name(i)).into_owned())
        .collect();
    assert_eq!(lossy, vec!["bad_\u{FFFD}.txt".to_string()]);
}

#[test]
fn journal_fixture_has_create_rename_move_delete() {
    let exp = expected();
    let buf = read("read_usn_journal.bin");
    let recs = records(&buf);
    let has = |name: &str, bit: u32| {
        recs.iter()
            .any(|r| r.name_lossy() == name && r.reason & bit != 0)
    };

    for n in [
        "hello.txt",
        "Ünïcödé 文件.md",
        "sub",
        "nested.txt",
        "a.rs",
        "deleted.txt",
    ] {
        assert!(has(n, reason::FILE_CREATE), "create {n}");
    }
    assert!(has("to_rename.txt", reason::RENAME_OLD_NAME));
    assert!(has("renamed.txt", reason::RENAME_NEW_NAME));
    assert!(has("deleted.txt", reason::FILE_DELETE));

    // The move: old name under the fixture root, new name under `sub`.
    let sub = recs
        .iter()
        .find(|r| r.name_lossy() == "sub" && r.is_dir())
        .expect("sub dir")
        .frn;
    let moved = |bit: u32| {
        recs.iter()
            .find(|r| r.name_lossy() == "moved.txt" && r.reason & bit != 0)
    };
    assert_eq!(
        moved(reason::RENAME_OLD_NAME).expect("old").parent_frn,
        exp.root_frn
    );
    assert_eq!(moved(reason::RENAME_NEW_NAME).expect("new").parent_frn, sub);

    // USNs increase monotonically within one read.
    assert!(recs.windows(2).all(|w| w[0].usn < w[1].usn));
}

/// Replays the captured journal as live changes. The capture made the tree
/// (create, rename, move, delete) and then removed it again, so:
/// - up to the capture's cleanup, base + delta (and its compaction) must
///   equal the expected tree;
/// - after the whole journal (folders are deleted by renaming them into
///   `$Extend\$Deleted` with `RENAME_NEW_NAME | FILE_DELETE`), nothing of
///   the tree may remain.
#[test]
fn journal_fixture_replays_to_expected_tree() {
    use fastfind_core::compact::compact;
    use fastfind_core::{ChangeBatch, Delta, Snapshot};
    use std::sync::Arc;

    let exp = expected();
    // Base: the volume root and the (pre-existing) fixture folder.
    let mut b = IndexBuilder::new(NTFS_ROOT_ID);
    b.push(
        exp.root_frn,
        NTFS_ROOT_ID,
        exp.root_name.encode_utf16(),
        fastfind_core::flags::DIR,
    )
    .unwrap();
    let base = Arc::new(b.finish(build(&[0u8; 8]).meta().clone()).unwrap().0);
    let buf = read("read_usn_journal.bin");
    let recs = records(&buf);
    let cleanup = recs
        .iter()
        .position(|r| r.reason & reason::FILE_DELETE != 0 && r.name_lossy() != "deleted.txt")
        .expect("capture cleanup records");

    let want: BTreeSet<(String, bool)> = exp
        .entries
        .iter()
        .map(|e| {
            let s: String = char::decode_utf16(e.path_utf16.iter().copied())
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect();
            (s, e.dir)
        })
        .collect();
    // Paths relative to the fixture folder (wherever it is now).
    let tree = |s: &Snapshot| -> BTreeSet<(String, bool)> {
        let Some(top) = s.lookup_id(exp.root_frn) else {
            return BTreeSet::new();
        };
        let prefix = format!("{}\\", s.path(top));
        (1..s.id_bound())
            .filter(|&i| s.contains(i))
            .filter_map(|i| {
                s.path(i)
                    .strip_prefix(&prefix)
                    .map(|rel| (rel.to_string(), s.is_dir(i)))
            })
            .collect()
    };

    let mut delta = Delta::new(&base);
    let mut batch = ChangeBatch::new();
    for r in &recs[..cleanup] {
        fastfind_ntfs::record_to_change(r, &mut batch);
    }
    let applied = delta.apply(&base, &batch).unwrap();
    assert!(
        applied > 0 && applied < batch.len(),
        "most records are no-ops"
    );
    let view = Snapshot::with_delta(base.clone(), Arc::new(delta.clone()), 1, None);
    assert_eq!(tree(&view), want, "base + delta");
    let compacted = Snapshot::from(compact(&view).unwrap());
    assert_eq!(tree(&compacted), want, "compacted");

    batch.clear();
    for r in &recs[cleanup..] {
        fastfind_ntfs::record_to_change(r, &mut batch);
    }
    delta.apply(&base, &batch).unwrap();
    let end = Snapshot::with_delta(base.clone(), Arc::new(delta), 2, None);
    assert!(
        end.lookup_id(exp.root_frn).is_none(),
        "fixture folder deleted"
    );
    assert_eq!(end.live_len(), 0, "only the root remains");
}

/// Corrupts real USN buffers thousands of ways (flipped bytes, changed
/// lengths, truncation) and parses each. Any outcome is fine except a panic
/// or a hang: the parser reads these bytes from the volume and must never
/// trust them.
#[test]
fn corrupted_usn_buffers_never_panic() {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut records = 0usize;
    for name in ["enum_usn_data.bin", "read_usn_journal.bin"] {
        let good = read(name);
        for round in 0..3000 {
            let mut buf = good.clone();
            match round % 4 {
                // Flip a few bytes anywhere.
                0 => {
                    for _ in 0..1 + rng() % 4 {
                        let i = (rng() % buf.len() as u64) as usize;
                        buf[i] ^= (rng() % 255 + 1) as u8;
                    }
                }
                // Truncate.
                1 => buf.truncate((rng() % (buf.len() as u64 + 1)) as usize),
                // Overwrite a 4-byte field (lengths and offsets live there)
                // with an extreme value.
                2 => {
                    let i = (rng() % (buf.len() as u64 - 4)) as usize & !3;
                    let v: u32 =
                        [0, 1, 7, 8, 59, 60, 0xFFFF, 0x7FFF_FFFF, u32::MAX][(rng() % 9) as usize];
                    buf[i..i + 4].copy_from_slice(&v.to_le_bytes());
                }
                // Random garbage of a random length.
                _ => {
                    buf.truncate((rng() % 300) as usize);
                    for b in &mut buf {
                        *b = rng() as u8;
                    }
                }
            }
            let Ok((_, recs)) = split_buffer(&buf) else {
                continue;
            };
            let mut batch = fastfind_core::ChangeBatch::new();
            for r in recs.flatten() {
                std::hint::black_box((r.name_units().count(), r.entry_flags(), r.is_dir()));
                fastfind_ntfs::record_to_change(&r, &mut batch);
                records += 1;
            }
        }
    }
    assert!(
        records > 10_000,
        "the corrupted buffers should still yield many records ({records})"
    );
}

/// A real MFT record (captured with the `capture_mft_fixture` example) of a
/// file with three hard links, two in one folder and one in a subfolder.
#[test]
fn captured_mft_record_lists_every_hard_link() {
    use fastfind_ntfs::mft::{
        attrs, collect_link_names, has_name, prepare, Attr, Fixups, LinkNames,
    };

    let path = fixtures().join("mft_record_hardlink.bin");
    let mut record = std::fs::read(path).unwrap();
    let header = prepare(&mut record, Fixups::Maybe).unwrap();
    assert!(header.in_use && !header.is_dir && header.base_ref == 0);
    // The count includes short (8.3) aliases, so it is at least the number of real names.
    assert!(header.link_count >= 3);

    let mut names: Vec<(u64, String)> = attrs(&record, &header)
        .filter_map(|a| match a {
            Attr::FileName(n) if !n.is_dos_alias() => Some((
                n.parent_ref,
                String::from_utf16(&n.units().collect::<Vec<_>>()).unwrap(),
            )),
            _ => None,
        })
        .collect();
    names.sort_by(|a, b| a.1.cmp(&b.1));
    let just_names: Vec<&str> = names.iter().map(|n| n.1.as_str()).collect();
    assert_eq!(
        just_names,
        ["ffcap_link_a.txt", "ffcap_link_b.txt", "ffcap_link_c.txt"]
    );
    // a and b share a folder; c is in another.
    assert_eq!(names[0].0, names[1].0);
    assert_ne!(names[0].0, names[2].0);

    let utf16le = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let record_of = |r: u64| r & 0x0000_FFFF_FFFF_FFFF;
    assert_eq!(
        has_name(
            &record,
            &header,
            record_of(names[2].0),
            &utf16le("ffcap_link_c.txt")
        ),
        Some(true)
    );
    assert_eq!(
        has_name(
            &record,
            &header,
            record_of(names[0].0),
            &utf16le("ffcap_link_c.txt")
        ),
        Some(false)
    );

    let mut out = LinkNames::default();
    assert!(collect_link_names(&mut record, 77, Fixups::Maybe, &mut out));
    assert_eq!(out.len(), 3);
    assert!(out
        .iter()
        .all(|(id, _, _)| id & 0x0000_FFFF_FFFF_FFFF == 77));
}
