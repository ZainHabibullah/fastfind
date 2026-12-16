//! Versioned binary index file: header, section table, raw POD sections.
//! See SPEC.md §6 (decision D2).
//!
//! ```text
//! Header  (32 B): magic "FFIDX\0\0\0", format_version u32, section_count u32, 16 B reserved
//! Table   (32 B each): kind u32, pad u32, offset u64, len u64, xxh3_64 u64
//! Sections: 8-byte aligned, little-endian
//! ```

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use bytemuck::{Pod, Zeroable};
use xxhash_rust::xxh3::xxh3_64;

use crate::error::CoreError;
use crate::index::{VolumeIndex, VolumeMeta, NONE};

#[cfg(not(target_endian = "little"))]
compile_error!("fastfind index files are little-endian; big-endian targets are not supported");

pub const MAGIC: [u8; 8] = *b"FFIDX\0\0\0";
/// Bump on any layout change. Old files are discarded, never migrated.
pub const FORMAT_VERSION: u32 = 2;

const HEADER_LEN: u64 = 32;
const TABLE_ENTRY_LEN: u64 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
enum Kind {
    Meta = 1,
    Entries = 2,
    Names = 3,
    Folded = 4,
    Seq = 5,
    RecToIdx = 6,
    NameRank = 7,
    Links = 8,
}

const KINDS: [Kind; 8] = [
    Kind::Meta,
    Kind::Entries,
    Kind::Names,
    Kind::Folded,
    Kind::Seq,
    Kind::RecToIdx,
    Kind::NameRank,
    Kind::Links,
];

#[derive(Clone, Copy, Debug, Default)]
struct Section {
    kind: u32,
    offset: u64,
    len: u64,
    hash: u64,
}

fn align8(x: u64) -> u64 {
    (x + 7) & !7
}

/// Writes `ix` to `path` atomically (temp file + rename).
pub fn save(ix: &VolumeIndex, path: &Path) -> Result<(), CoreError> {
    save_with_meta(ix, &ix.meta, path)
}

/// Like [`save`], but stores `meta` instead of the index's own metadata
/// (used to record a newer journal position without copying the index).
pub fn save_with_meta(ix: &VolumeIndex, meta: &VolumeMeta, path: &Path) -> Result<(), CoreError> {
    let meta_json = serde_json::to_vec(meta)?;
    let payloads: [&[u8]; 8] = [
        &meta_json,
        bytemuck::cast_slice(&ix.entries),
        &ix.names,
        &ix.folded,
        bytemuck::cast_slice(&ix.seq),
        bytemuck::cast_slice(&ix.rec_to_idx),
        bytemuck::cast_slice(&ix.name_rank),
        bytemuck::cast_slice(&ix.links),
    ];

    let mut sections = [Section::default(); 8];
    let mut offset = align8(HEADER_LEN + TABLE_ENTRY_LEN * KINDS.len() as u64);
    for (i, (kind, data)) in KINDS.iter().zip(payloads.iter()).enumerate() {
        sections[i] = Section {
            kind: *kind as u32,
            offset,
            len: data.len() as u64,
            hash: xxh3_64(data),
        };
        offset = align8(offset + data.len() as u64);
    }

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A fresh file of our own: `create_new` fails rather than follow or
    // truncate anything already at that name (the folder may be writable by
    // less-privileged programs than the one saving). The name is not
    // predictable from outside the process.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let tmp = path.with_extension(format!("{}-{nonce:08x}.tmp", std::process::id()));
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let written = (|| -> Result<(), CoreError> {
        let mut w = BufWriter::with_capacity(1 << 20, created);
        w.write_all(&MAGIC)?;
        w.write_all(&FORMAT_VERSION.to_le_bytes())?;
        w.write_all(&(KINDS.len() as u32).to_le_bytes())?;
        w.write_all(&[0u8; 16])?;
        for s in &sections {
            w.write_all(&s.kind.to_le_bytes())?;
            w.write_all(&0u32.to_le_bytes())?;
            w.write_all(&s.offset.to_le_bytes())?;
            w.write_all(&s.len.to_le_bytes())?;
            w.write_all(&s.hash.to_le_bytes())?;
        }
        let mut pos = HEADER_LEN + TABLE_ENTRY_LEN * KINDS.len() as u64;
        for (s, data) in sections.iter().zip(payloads.iter()) {
            let pad = (s.offset - pos) as usize;
            w.write_all(&[0u8; 8][..pad])?;
            w.write_all(data)?;
            pos = s.offset + s.len;
        }
        w.flush()?;
        w.into_inner()
            .map_err(|e| CoreError::Io(e.into_error()))?
            .sync_all()?;
        Ok(())
    })();
    // Replacing the cache file is the one rename this tool does; it never
    // touches a user file.
    let done = written.and_then(|()| std::fs::rename(&tmp, path).map_err(CoreError::from));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

fn read_u32(b: &[u8], at: usize) -> u32 {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(a)
}

fn read_u64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

fn read_section<T: Pod + Zeroable>(
    f: &mut File,
    s: &Section,
    file_len: u64,
) -> Result<Vec<T>, CoreError> {
    let size = std::mem::size_of::<T>() as u64;
    if !s.len.is_multiple_of(size) || s.offset.checked_add(s.len).is_none_or(|end| end > file_len) {
        return Err(CoreError::Format(format!(
            "section {} has bad bounds",
            s.kind
        )));
    }
    if s.len > MAX_SECTION_BYTES {
        return Err(CoreError::TooLarge("section"));
    }
    let count = usize::try_from(s.len / size).map_err(|_| CoreError::TooLarge("section"))?;
    // The size comes from the file: fail instead of aborting if it cannot
    // be allocated.
    let mut v: Vec<T> = Vec::new();
    v.try_reserve_exact(count)
        .map_err(|_| CoreError::TooLarge("section"))?;
    v.resize(count, T::zeroed());
    f.seek(SeekFrom::Start(s.offset))?;
    f.read_exact(bytemuck::cast_slice_mut(&mut v))?;
    if xxh3_64(bytemuck::cast_slice(&v)) != s.hash {
        return Err(CoreError::Format(format!(
            "section {} checksum mismatch",
            s.kind
        )));
    }
    Ok(v)
}

/// Loads and validates an index file.
pub fn load(path: &Path) -> Result<VolumeIndex, CoreError> {
    let mut f = File::open(path)?;
    let file_len = f.metadata()?.len();
    let mut header = [0u8; HEADER_LEN as usize];
    f.read_exact(&mut header)?;
    if header[..8] != MAGIC {
        return Err(CoreError::Format("not a fastfind index (bad magic)".into()));
    }
    let version = read_u32(&header, 8);
    if version != FORMAT_VERSION {
        return Err(CoreError::Version {
            found: version,
            expected: FORMAT_VERSION,
        });
    }
    let count = read_u32(&header, 12) as usize;
    if count > 64 {
        return Err(CoreError::Format(format!(
            "implausible section count {count}"
        )));
    }
    let mut table = vec![0u8; count * TABLE_ENTRY_LEN as usize];
    f.read_exact(&mut table)?;
    let mut found: [Option<Section>; 9] = [None; 9];
    for i in 0..count {
        let at = i * TABLE_ENTRY_LEN as usize;
        let s = Section {
            kind: read_u32(&table, at),
            offset: read_u64(&table, at + 8),
            len: read_u64(&table, at + 16),
            hash: read_u64(&table, at + 24),
        };
        if let Some(slot) = found.get_mut(s.kind as usize) {
            *slot = Some(s);
        }
    }
    let get = |k: Kind| {
        found[k as usize].ok_or_else(|| CoreError::Format(format!("missing section {k:?}")))
    };

    let meta_bytes: Vec<u8> = read_section(&mut f, &get(Kind::Meta)?, file_len)?;
    let meta: VolumeMeta = serde_json::from_slice(&meta_bytes)?;
    let ix = VolumeIndex {
        entries: read_section(&mut f, &get(Kind::Entries)?, file_len)?,
        names: read_section(&mut f, &get(Kind::Names)?, file_len)?,
        folded: read_section(&mut f, &get(Kind::Folded)?, file_len)?,
        seq: read_section(&mut f, &get(Kind::Seq)?, file_len)?,
        rec_to_idx: read_section(&mut f, &get(Kind::RecToIdx)?, file_len)?,
        name_rank: read_section(&mut f, &get(Kind::NameRank)?, file_len)?,
        links: read_section(&mut f, &get(Kind::Links)?, file_len)?,
        meta,
        dir_paths: std::sync::OnceLock::new(),
        name_order: std::sync::OnceLock::new(),
    };
    validate(&ix)?;
    Ok(ix)
}

/// Checks the structural invariants other code relies on, so a corrupt or
/// hostile file produces an error instead of a panic later.
fn validate(ix: &VolumeIndex) -> Result<(), CoreError> {
    let bad = |m: &str| Err(CoreError::Format(m.to_string()));
    let n = ix.entries.len();
    if n == 0 || n >= NONE as usize {
        return bad("entry count out of range");
    }
    if ix.names.len() != ix.folded.len() || ix.seq.len() != n || ix.name_rank.len() != n {
        return bad("section lengths disagree");
    }
    if !ix.meta.drive.is_ascii_alphabetic() {
        return bad("drive is not a letter");
    }
    // Entry 0 is the root: an empty name at offset 0, no parent, a folder.
    let root = &ix.entries[0];
    if root.name_off != 0 || root.name_len != 0 || root.parent != NONE || !root.is_dir() {
        return bad("malformed root entry");
    }
    // Names are laid out in entry order with nothing between them: each is
    // followed by exactly one NUL and contains none. The scan loops rely on
    // every arena byte belonging to exactly one entry.
    let mut next = 0usize;
    for (i, e) in ix.entries.iter().enumerate() {
        let start = e.name_off as usize;
        let len = e.name_len as usize;
        let end = start + len;
        if start != next || end >= ix.names.len() || ix.names[end] != 0 || ix.folded[end] != 0 {
            return bad("name offsets out of order or out of range");
        }
        if len > MAX_NAME_BYTES {
            return bad("name length out of range");
        }
        if ix.names[start..end].contains(&0) || ix.folded[start..end].contains(&0) {
            return bad("NUL inside a name");
        }
        next = end + 1;
        if e.parent != NONE {
            match ix.entries.get(e.parent as usize) {
                Some(_) if e.parent as usize != i => {}
                _ => return bad("parent out of range or itself"),
            }
        }
    }
    if next != ix.names.len() {
        return bad("bytes after the last name");
    }
    // No parent cycles: walk up from every entry, marking what is known to
    // reach the root or an orphan. 0 = unseen, 1 = on the current walk,
    // 2 = known good.
    let mut state = vec![0u8; n];
    let mut walk: Vec<u32> = Vec::new();
    for i in 0..n {
        let mut cur = i as u32;
        walk.clear();
        loop {
            match state[cur as usize] {
                2 => break,
                1 => return bad("parent cycle"),
                _ => {}
            }
            state[cur as usize] = 1;
            walk.push(cur);
            let p = ix.entries[cur as usize].parent;
            if p == NONE {
                break;
            }
            cur = p;
        }
        for &w in &walk {
            state[w as usize] = 2;
        }
    }
    if ix.rec_to_idx.iter().any(|&i| i != NONE && i as usize >= n) {
        return bad("record map index out of range");
    }
    // Hard links: sorted by (record, entry), each entry listed once, and each
    // an additional name of a record that has a first name.
    let mut linked = vec![false; n];
    let mut prev: Option<(u64, u32)> = None;
    for l in &ix.links {
        if prev.is_some_and(|p| p >= (l.rec, l.idx)) {
            return bad("hard links out of order");
        }
        prev = Some((l.rec, l.idx));
        let first = usize::try_from(l.rec)
            .ok()
            .and_then(|r| ix.rec_to_idx.get(r).copied())
            .filter(|&p| p != NONE);
        match (first, linked.get_mut(l.idx as usize)) {
            (Some(p), Some(seen)) if p != l.idx && l.idx != 0 && !*seen => *seen = true,
            _ => return bad("hard link does not belong to a record"),
        }
    }
    let mut seen = vec![false; n];
    for &r in &ix.name_rank {
        match seen.get_mut(r as usize) {
            Some(s) if !*s => *s = true,
            _ => return bad("name rank is not a permutation"),
        }
    }
    Ok(())
}

/// Longest name accepted from a file: NTFS names are at most 255 UTF-16
/// units, which is at most 765 bytes here.
const MAX_NAME_BYTES: usize = 765;
/// Largest section accepted from a file (the name arenas are addressed with
/// 32-bit offsets, and nothing else comes close).
const MAX_SECTION_BYTES: u64 = 1 << 34;
/// Index files read from one directory at most.
const MAX_INDEX_FILES: usize = 64;

/// Loads every `*.ffidx` in `dir` in parallel (one thread per file),
/// keeping volumes whose drive is in `drives` (all if empty), sorted by
/// drive. Unreadable files are returned separately so the caller can say
/// so; a missing directory is not an error (nothing is loaded).
pub fn load_dir(dir: &Path, drives: &[char]) -> (Vec<VolumeIndex>, Vec<(PathBuf, CoreError)>) {
    load_dir_except(dir, drives, &[])
}

/// [`load_dir`], not reading files whose name is in `skip` (a volume's file
/// name is fixed, so these are volumes already loaded from elsewhere).
fn load_dir_except(
    dir: &Path,
    drives: &[char],
    skip: &[String],
) -> (Vec<VolumeIndex>, Vec<(PathBuf, CoreError)>) {
    let mut files: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "ffidx"))
            .filter(|p| {
                !p.file_name()
                    .is_some_and(|f| skip.iter().any(|s| f.to_string_lossy() == s.as_str()))
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    files.truncate(MAX_INDEX_FILES);
    let mut loaded: Vec<(PathBuf, Result<VolumeIndex, CoreError>)> = Vec::new();
    // A few threads at a time: the count of files is not ours to trust.
    for batch in files.chunks(8) {
        loaded.extend(std::thread::scope(|s| {
            let hs: Vec<_> = batch
                .iter()
                .map(|p| (p.clone(), s.spawn(move || load(p))))
                .collect();
            hs.into_iter()
                .map(|(p, h)| {
                    let r = h.join().unwrap_or_else(|_| {
                        Err(CoreError::Format("loader thread panicked".into()))
                    });
                    (p, r)
                })
                .collect::<Vec<_>>()
        }));
    }
    let mut out: Vec<VolumeIndex> = Vec::new();
    let mut bad = Vec::new();
    for (p, r) in loaded {
        match r {
            Ok(ix) => {
                // A volume's index has one name; a stray copy under another
                // name, or a second file for a drive, is not loaded.
                let named = p
                    .file_name()
                    .is_some_and(|f| f.to_string_lossy() == index_file_name(ix.meta()));
                if !named {
                    bad.push((
                        p,
                        CoreError::Format("file name does not match its volume".into()),
                    ));
                } else if out.iter().any(|o| o.meta().drive == ix.meta().drive) {
                    bad.push((
                        p,
                        CoreError::Format("second index for the same drive".into()),
                    ));
                } else if drives.is_empty() || drives.contains(&ix.meta().drive) {
                    out.push(ix);
                }
            }
            Err(e) => bad.push((p, e)),
        }
    }
    out.sort_by_key(|ix| ix.meta().drive);
    (out, bad)
}

/// [`load_dir`] over several folders, most trusted first: a drive found in
/// an earlier folder is not taken from a later one.
pub fn load_dirs(
    dirs: &[PathBuf],
    drives: &[char],
) -> (Vec<VolumeIndex>, Vec<(PathBuf, CoreError)>) {
    let mut out: Vec<VolumeIndex> = Vec::new();
    let mut bad = Vec::new();
    for dir in dirs {
        let have: Vec<String> = out.iter().map(|ix| index_file_name(ix.meta())).collect();
        let (found, b) = load_dir_except(dir, drives, &have);
        tracing::debug!(dir = %dir.display(), indexes = found.len(), "index folder read");
        bad.extend(b);
        for ix in found {
            if !out.iter().any(|o| o.meta().drive == ix.meta().drive) {
                out.push(ix);
            }
        }
    }
    out.sort_by_key(|ix| ix.meta().drive);
    (out, bad)
}

/// File name a volume's index is saved under in the index directory.
pub fn index_file_name(meta: &VolumeMeta) -> String {
    format!("{:08X}.ffidx", meta.volume_serial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::tests::{id, meta, ROOT_ID};
    use crate::builder::IndexBuilder;
    use crate::index::flags;
    use crate::CoreError;

    fn sample() -> VolumeIndex {
        let mut b = IndexBuilder::new(ROOT_ID);
        b.push(id(10, 1), id(5, 5), "Users".encode_utf16(), flags::DIR)
            .unwrap();
        b.push(id(11, 1), id(10, 1), "Ünïcödé 文件.md".encode_utf16(), 0)
            .unwrap();
        b.push(id(12, 3), id(10, 1), [0x61u16, 0xD800], 0).unwrap();
        b.finish(meta('C')).unwrap().0
    }

    /// xorshift64*, for the corruption tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    /// Saves `ix` as it is (checksums are computed over whatever it holds,
    /// like an attacker would) and loads it back.
    fn reload(ix: &VolumeIndex) -> Result<VolumeIndex, CoreError> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.ffidx");
        save(ix, &p).unwrap();
        load(&p)
    }

    #[test]
    fn crafted_indexes_with_valid_checksums_are_rejected() {
        let good = crate::synth::generate(300, 9).unwrap();
        assert!(reload(&good).is_ok());
        let dirs: Vec<usize> = (1..good.len())
            .filter(|&i| good.entries[i].is_dir())
            .collect();
        let (a, b) = (dirs[0], dirs[1]);
        type Corrupt = Box<dyn Fn(&mut VolumeIndex)>;
        let cases: Vec<(&str, Corrupt)> = vec![
            (
                "gap between names",
                Box::new(|ix| {
                    // Shift every name after the first entry right by 4 bytes.
                    let at = ix.entries[1].name_off as usize;
                    for arena in [&mut ix.names, &mut ix.folded] {
                        arena.splice(at..at, *b"rep\0");
                    }
                    for e in &mut ix.entries[1..] {
                        e.name_off += 4;
                    }
                }),
            ),
            (
                "root not at offset 0",
                Box::new(|ix| {
                    for arena in [&mut ix.names, &mut ix.folded] {
                        arena.splice(0..0, *b"x\0");
                    }
                    for e in &mut ix.entries {
                        e.name_off += 2;
                    }
                }),
            ),
            (
                "bytes after the last name",
                Box::new(|ix| {
                    ix.names.extend_from_slice(b"tail\0");
                    ix.folded.extend_from_slice(b"tail\0");
                }),
            ),
            (
                "NUL inside a name",
                Box::new(|ix| {
                    let e = ix.entries[5];
                    ix.folded[e.name_off as usize] = 0;
                }),
            ),
            (
                "parent cycle",
                Box::new(move |ix| {
                    ix.entries[a].parent = b as u32;
                    ix.entries[b].parent = a as u32;
                }),
            ),
            (
                "self parent",
                Box::new(move |ix| ix.entries[a].parent = a as u32),
            ),
            (
                "parent out of range",
                Box::new(|ix| ix.entries[3].parent = 1_000_000),
            ),
            (
                "rank not a permutation",
                Box::new(|ix| ix.name_rank[4] = ix.name_rank[5]),
            ),
            (
                "record map out of range",
                Box::new(|ix| ix.rec_to_idx[0] = 999_999),
            ),
            ("drive not a letter", Box::new(|ix| ix.meta.drive = '\\')),
            (
                "root with a parent",
                Box::new(|ix| ix.entries[0].parent = 1),
            ),
        ];
        for (what, corrupt) in cases {
            let mut ix = good.clone();
            corrupt(&mut ix);
            assert!(reload(&ix).is_err(), "accepted an index with: {what}");
        }
    }

    #[test]
    fn random_corruptions_never_panic_or_hang() {
        use crate::{search, Mode, Query, SearchOptions, Snapshot, Sort};
        let good = crate::synth::generate(400, 11).unwrap();
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut loaded = 0;
        for _ in 0..400 {
            let mut ix = good.clone();
            for _ in 0..1 + rng.below(3) {
                let i = rng.below(ix.entries.len());
                let v = rng.next() as u32;
                match rng.below(9) {
                    0 => ix.entries[i].parent = v % (ix.entries.len() as u32 + 3),
                    1 => {
                        ix.entries[i].name_off =
                            ix.entries[i].name_off.wrapping_add(v % 7).wrapping_sub(3)
                    }
                    2 => {
                        ix.entries[i].name_len = ix.entries[i]
                            .name_len
                            .wrapping_add((v % 5) as u16)
                            .wrapping_sub(2)
                    }
                    3 => ix.entries[i].flags = v as u8,
                    4 => {
                        let j = rng.below(ix.names.len());
                        ix.names[j] = v as u8;
                    }
                    5 => {
                        let j = rng.below(ix.folded.len());
                        ix.folded[j] = v as u8;
                    }
                    6 => {
                        let j = rng.below(ix.name_rank.len());
                        ix.name_rank[i] = ix.name_rank[j];
                    }
                    7 => {
                        let j = rng.below(ix.rec_to_idx.len());
                        ix.rec_to_idx[j] = v % (ix.entries.len() as u32 + 3);
                    }
                    _ => ix.seq[i] = v as u16,
                }
            }
            // Whatever loads must be safe to use: search every way and build
            // every path. The test passes by finishing without a panic.
            let Ok(ix) = reload(&ix) else { continue };
            loaded += 1;
            let snap = Snapshot::from(ix);
            for text in ["", "re", "report", "path:a", "a\\b", "*.rs", "!e"] {
                let q = Query::parse(text, Mode::Substring, false).unwrap();
                for sort in [Sort::Name, Sort::Path] {
                    let opts = SearchOptions {
                        sort,
                        ..SearchOptions::default()
                    };
                    let r = search(&[&snap], &q, &opts);
                    for h in r.hits.iter().take(50) {
                        std::hint::black_box(snap.path(h.idx));
                    }
                }
            }
        }
        // Many corruptions only change data (a flag, a letter) and load fine.
        assert!(loaded > 20, "only {loaded} corrupted indexes loaded");
    }

    #[test]
    fn builder_breaks_parent_cycles() {
        // A scan of a live volume can read A under B, then B under A.
        let mut b = IndexBuilder::new(ROOT_ID);
        b.push(id(10, 1), id(11, 1), "a".encode_utf16(), flags::DIR)
            .unwrap();
        b.push(id(11, 1), id(10, 1), "b".encode_utf16(), flags::DIR)
            .unwrap();
        b.push(id(12, 1), id(11, 1), "f.txt".encode_utf16(), 0)
            .unwrap();
        let (ix, stats) = b.finish(meta('C')).unwrap();
        assert_eq!(stats.orphans, 1);
        assert!(reload(&ix).is_ok(), "a built index must always load");
        let path = ix.path(3);
        assert!(path.ends_with("f.txt") && path.len() < 40, "{path}");
    }

    #[test]
    fn earlier_folders_win_and_their_volumes_are_not_read_again() {
        let trusted = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let c = sample();
        let name = index_file_name(c.meta());
        save(&c, &trusted.path().join(&name)).unwrap();
        // The later folder holds garbage under the same volume's name (it
        // must not even be opened) and a real index for another drive.
        std::fs::write(other.path().join(&name), b"not an index").unwrap();
        let mut b = IndexBuilder::new(ROOT_ID);
        b.push(id(10, 1), id(5, 5), "d.txt".encode_utf16(), 0)
            .unwrap();
        let mut m = meta('D');
        m.volume_serial = 0xD00D;
        let d = b.finish(m).unwrap().0;
        save(&d, &other.path().join(index_file_name(d.meta()))).unwrap();

        let dirs = [trusted.path().to_path_buf(), other.path().to_path_buf()];
        let (loaded, bad) = load_dirs(&dirs, &[]);
        assert!(bad.is_empty(), "{bad:?}");
        let drives: Vec<char> = loaded.iter().map(|ix| ix.meta().drive).collect();
        assert_eq!(drives, ['C', 'D']);
        assert_eq!(loaded[0].len(), c.len());
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.ffidx");
        let ix = sample();
        save(&ix, &p).unwrap();
        let back = load(&p).unwrap();
        assert_eq!(back.entries, ix.entries);
        assert_eq!(back.names, ix.names);
        assert_eq!(back.folded, ix.folded);
        assert_eq!(back.seq, ix.seq);
        assert_eq!(back.rec_to_idx, ix.rec_to_idx);
        assert_eq!(back.name_rank, ix.name_rank);
        assert_eq!(back.meta, ix.meta);
        assert_eq!(back.path(2), "C:\\Users\\Ünïcödé 文件.md");
        assert!(!p.with_extension("tmp").exists());
    }

    #[test]
    fn corrupted_byte_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.ffidx");
        save(&sample(), &p).unwrap();
        let mut bytes = std::fs::read(&p).unwrap();
        let last = bytes.len() - 3;
        bytes[last] ^= 0xFF;
        std::fs::write(&p, bytes).unwrap();
        assert!(matches!(load(&p), Err(CoreError::Format(_))));
    }

    #[test]
    fn wrong_version_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.ffidx");
        save(&sample(), &p).unwrap();
        let mut bytes = std::fs::read(&p).unwrap();
        bytes[8..12].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&p, bytes).unwrap();
        assert!(matches!(
            load(&p),
            Err(CoreError::Version { found: 99, .. })
        ));
    }

    #[test]
    fn truncated_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.ffidx");
        save(&sample(), &p).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        std::fs::write(&p, &bytes[..bytes.len() / 2]).unwrap();
        assert!(load(&p).is_err());
    }
}
