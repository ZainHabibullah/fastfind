# fastfind — Specification (Phase 0)

Status: **draft, awaiting approval**. Numbers marked *(est.)* are estimates, not measurements.
Every estimate gets replaced by a measured number in the phase that can measure it.

## 0. Environment found during Phase 0

| Item | Found |
|---|---|
| OS | Windows 10 Pro 19045, x64 |
| CPU / RAM | 8 logical processors, 23.9 GB |
| Volumes | C: 367 GB, D: 113 GB, E:/F:/G: 667 GB each, all fixed NTFS |
| Shell elevation | **not** elevated |
| Rust toolchain | **not installed** (installing rustup + MSVC Build Tools now) |
| git | 2.55 |

So "typical 8-core machine" in the targets means 8 logical CPUs here. Benchmarks report that.

---

## 1. Goals and non-goals

**Goals:** index the names of every file and folder on local NTFS volumes in seconds, keep the index
current through the USN journal, and answer as-you-type queries over millions of entries in milliseconds.

**Non-goals (v1):** file contents search, network shares as first-class volumes, multi-user
servers, writing to the file system in any way.

**Hard rule:** read-only. Volume handles are opened with `GENERIC_READ` and full sharing. Files are
opened only for metadata (`FILE_READ_ATTRIBUTES`) and never for data. The tool does not create,
delete or modify files, and it does not create a USN journal (see D5).

---

## 2. Workspace layout

```
fastfind/
├─ Cargo.toml              # [workspace], shared deps, [workspace.lints], release profile
├─ crates/
│  ├─ core/   fastfind-core  # index, delta, query parser, search, persistence, fallback walker
│  ├─ ntfs/   fastfind-ntfs  # Win32: volumes, FSCTL_ENUM/READ_USN, USN parser, elevation, metadata
│  ├─ cli/    fastfind-cli   # bin `fastfind` (clap)
│  └─ gui/    fastfind-gui   # bin `fastfind-gui` (eframe), Phase 4
├─ benches/ (inside core)    # criterion: synthetic 2M index
└─ tests/fixtures/           # captured raw USN buffers (.bin) + expected JSON
```

- `core` has **no Win32 dependency** and builds and tests on any OS. It defines two traits that
  `ntfs` implements:
  - `trait VolumeScanner { fn scan(&self, sink: &mut IndexBuilder) -> Result<ScanState> }`
  - `trait ChangeFeed { fn poll(&mut self, out: &mut Vec<Change>) -> Result<FeedStatus> }`
- The USN **record parser** in `ntfs` is pure safe Rust over `&[u8]`, so the fixture tests run
  without Windows APIs. Only the `DeviceIoControl` wrappers are `cfg(windows)`.
- The fallback walker (`jwalk`) is portable and lives in `core::walk`.

---

## 3. Indexer: NTFS fast path

1. Open `\\.\C:` with `CreateFileW(GENERIC_READ, FILE_SHARE_READ|WRITE|DELETE, OPEN_EXISTING)`.
2. `FSCTL_QUERY_USN_JOURNAL` → `UsnJournalID`, `NextUsn`, `LowestValidUsn`. Saved with the index.
   If the journal is missing (`ERROR_JOURNAL_NOT_ACTIVE`), the volume goes to the fallback walker
   (D5 asks whether we may create one instead).
3. Loop `FSCTL_ENUM_USN_DATA` with `MFT_ENUM_DATA_V1 { StartFileReferenceNumber, LowUsn: 0,
   HighUsn: NextUsn, MinMajorVersion: 2, MaxMajorVersion: 3 }` into a **1 MiB** buffer. The first
   8 bytes are the next start FRN, followed by packed `USN_RECORD_V2`/`V3` records. Stop on
   `ERROR_HANDLE_EOF`.
4. Parse each record with bounds checks: `RecordLength`, `MajorVersion`, FRN, parent FRN,
   `FileAttributes`, `FileNameOffset`/`Length`. V2 uses 64-bit FRNs. V3 uses 128-bit `FILE_ID_128`
   (on NTFS the upper half is zero, so we narrow it and treat a non-zero upper half as an error).
   V4 (range tracking) and unknown versions are skipped with a counter. A malformed `RecordLength`
   aborts that buffer with an error. It never makes us read out of bounds.
5. Feed `(frn, parent_frn, name_utf16, attrs)` into `IndexBuilder`. The builder resolves parents in
   a second pass, because children can come before their parent.
6. Volumes are indexed in parallel, one OS thread per volume (I/O-bound per device). Parsing within
   a volume runs on the same thread. A pipelined variant (one thread doing ioctls, rayon parsing)
   is tried in Phase 1 only if profiling shows parsing is the bottleneck.

**FRN layout:** low 48 bits = MFT record number, high 16 bits = sequence number. The root directory
is record 5. Paths are rebuilt by walking `parent` links up to the root and prefixing `C:\`. Entries
whose parent chain doesn't reach root (metafiles, races) get an `ORPHAN` flag and show as `C:\?\name`.
Walks stop at depth 512 to guard against cycles.

**Known limitations of `FSCTL_ENUM_USN_DATA`:** it returns one name per MFT record, so the other names of
a hard-linked file are read separately (§19). Alternate data streams are not listed. It gives no
size or timestamps (see §8).

---

## 4. Index data structures

One `VolumeIndex` per volume. All arrays are flat, `#[repr(C)]` and `bytemuck::Pod`.

```rust
#[repr(C)] #[derive(Pod, Zeroable, Clone, Copy)]
struct Entry {          // 12 bytes
    name_off: u32,      // offset into `names` and `folded`
    parent:   u32,      // index of parent entry, u32::MAX = none
    name_len: u16,      // bytes (NTFS max 255 UTF-16 units → ≤ 765 UTF-8 bytes; fits)
    flags:    u8,       // DIR | HIDDEN | SYSTEM | REPARSE | ORPHAN | LOSSY_NAME
    _pad:     u8,
}

struct BaseIndex {
    entries:   Vec<Entry>,
    names:     Vec<u8>,   // WTF-8, each name followed by 0x00
    folded:    Vec<u8>,   // case-folded names, byte-for-byte parallel to `names`
    seq:       Vec<u16>,  // FRN sequence number per entry (stale-FRN detection)
    rec_to_idx: Vec<u32>, // MFT record number → entry index (u32::MAX = none)
    name_rank: Vec<u32>,  // position of each entry in name order (presorted)
    meta: VolumeMeta,     // letter, serial, fs, journal id, next USN, scan method
}
```

### Why UTF-8 (WTF-8) and not UTF-16 — decision

- About **half the memory** for the mostly-ASCII names on Windows volumes.
- `memchr::memmem`, `regex::bytes` and `nucleo-matcher`'s ASCII fast path all work on bytes
  directly. UTF-16 would need conversion or separate implementations.
- NTFS names can contain **unpaired surrogates**. WTF-8 encodes those losslessly, so the original
  name round-trips. Such entries get the `LOSSY_NAME` flag and display with U+FFFD.
- Cost: one UTF-16→UTF-8 conversion per name at index time (cheap, done once).

### Case folding

`folded` holds the same bytes as `names`, with each character replaced by its Unicode simple
lowercase mapping **only when the result has the same UTF-8 length**. This keeps both arenas
byte-for-byte parallel, so one `name_off` serves both, and a match position in `folded` is the match
position in `names`. Queries are folded the same way. The trade-off is a handful of characters whose
lowercase form has a different byte length (for example U+212A KELVIN SIGN, U+0130 'İ'). They are
compared case-sensitively. This is documented and tested.

### Memory per entry *(est.)*

| Part | Bytes |
|---|---|
| `Entry` | 12 |
| `seq` | 2 |
| `name_rank` | 4 |
| `rec_to_idx` (≈1.2 slots per live entry, free MFT records) | ~5 |
| `names` + `folded` (avg name ~25 B + NUL, ×2) | ~52 |
| **Total** | **~75 B** |

That puts 2M entries at roughly **150 MB** *(est.)*, under the 100 B/entry target. Phase 1 measures the
real average name length on C: and reports the real per-entry figure. `fastfind stats` prints both
the computed structure sizes and the process working set.

u32 indices and offsets limit one volume to about 4 G entries and a 4 GiB name arena. That is far
beyond real volumes, and the builder returns an error rather than overflow.

---

## 5. Concurrency and live updates

### Decision: immutable base + small delta, published with `arc-swap`

```
Snapshot { base: Arc<BaseIndex>, delta: Arc<Delta>, generation: u64 }
ArcSwap<Snapshot> per volume
```

- **Queries** call `load_full()`. That takes a few nanoseconds and never blocks, even while an update
  or compaction is running. A query (and the GUI rows it shows) keeps its snapshot alive, so entry
  indices stay valid while the user scrolls.
- **Delta** holds:
  - `tombstones`: deleted base entries (sorted `Vec<u32>` or a bitset once it's large)
  - `overrides`: base index → new name/parent/flags (renames and moves; children keep their
    `parent` index, so a moved folder moves its whole subtree for free)
  - `added`: new entries in their own small arenas, with indices `base.len()..`
  - `frn_added`: FRN → added index
- **Journal thread** (one per volume) builds the next delta. It clones the current delta
  (small: thousands of entries, not millions), applies a batch, and swaps in a new `Snapshot`. Each
  publish costs O(delta size).
- **Compaction**: when the delta passes ~50k changes or has been idle 60 s with any changes, a
  background thread merges base and delta into a new base and swaps it in. Peak memory roughly
  doubles for that volume during the merge *(est. few hundred ms for 2M entries)*.

**Rejected alternatives:**
- `parking_lot::RwLock<VolumeIndex>` with in-place mutation. Simple, but a 20–30 ms scan holds the
  read lock, so the writer waits, and later readers wait behind the writer. The GUI holding indices
  across frames also needs a lock or stable IDs. Worse latency tail, and it couples UI and indexer.
- `arc-swap` of a full copy per change. Copying ~150 MB per batch is far too expensive.

### Journal reading

- `FSCTL_READ_USN_JOURNAL` with `READ_USN_JOURNAL_DATA_V1 { StartUsn, ReasonMask, ReturnOnlyOnClose:
  0, Timeout: 0, BytesToWaitFor: 0, UsnJournalID, MinMajorVersion: 2, MaxMajorVersion: 3 }`, polled
  every **250 ms**. That is well inside the ~1 s visibility target and makes shutdown trivial. We
  switch to blocking or overlapped reads only if measured CPU while idle is meaningful.
- Apply rules (idempotent, keyed by FRN, because one file produces many records):
  - `FILE_CREATE` → upsert(frn, parent, name, attrs)
  - `RENAME_NEW_NAME` → upsert (name and/or parent change)
  - `RENAME_OLD_NAME` → ignored (the matching NEW_NAME carries the final state)
  - `FILE_DELETE` → tombstone, if the sequence number matches
  - `BASIC_INFO_CHANGE` → update the hidden/system flags
- The sequence number guards against FRN reuse: a record whose sequence number differs from the
  stored one replaces the stale entry.
- **Reset or wrap:** a `UsnJournalID` mismatch at startup, `ERROR_JOURNAL_ENTRY_DELETED` (USN older than
  `LowestValidUsn`) or `ERROR_JOURNAL_DELETE_IN_PROGRESS` triggers a full re-index of that volume in the
  background. The old snapshot keeps serving queries until the new one is swapped in.

### As built in Phase 3 (deviations and details)

- **Delta** (`core::delta`): a stale bitset over the base (allocated on first change), `items` holding
  the current state of changed base entries and of new entries, `pos` (id → item), its own name
  arenas, and `recs` (record number → id, for records whose mapping differs from the base). Ids are
  stable: a changed base entry keeps its base index, so a renamed or moved folder carries its subtree
  with no further work. Items record whether a base folder `moved` (name or parent changed).
- **Apply rules as built:** every journal record is an upsert of the state it carries (a no-op when
  nothing changed), except `FILE_DELETE` (delete, sequence-checked) and a lone `RENAME_OLD_NAME`
  (skipped). Treating every record as an upsert is self-healing and costs a hash lookup and a short name
  compare. Windows deletes folders by renaming them into `$Extend\$Deleted` with
  `RENAME_NEW_NAME | FILE_DELETE`; the delete wins. The captured fixture covers this.
- **Snapshot** (`core::snapshot`) = base + delta + generation + journal position. Everything that
  depends on the delta is computed on first use and cached in the snapshot, so its cost scales with
  the delta, not the volume:
  - *name keys* of changed entries: binary search into the base name order. Base entries use `(rank+1)<<32`,
    and changed entries fall between ranks.
  - *path overlay*: folded paths of changed folders, new folders, and every base folder below a moved
    folder (found through a cached child-folder index).
  - *folder keys* for path sort: binary search of overlay paths into base folder order, comparing
    component by component.
- **Search** reads through the snapshot: stale base entries are skipped in the base scan, and live
  items get the full query check. With an empty delta, the Phase 2 code paths run unchanged (direct rank
  compare, packed path keys).
- **Compaction** (`core::compact`) is O(n) with no per-entry allocation: entries are copied in id order
  and renumbered densely, the name order is a merge of the base order with the slotted changed
  entries, and the record map is remapped. It runs on the live thread (not a separate one) when the
  delta reaches 50k or after 60 s idle. The old snapshot keeps serving while it runs.
- **Live loop** (`core::live`): `ChangeFeed` trait (USN journal in `ntfs::UsnFeed`), `Updater`
  (base + delta + feed; one-shot catch-up), and `LiveVolume`, a thread that polls every 250 ms,
  publishes through `ArcSwap`, compacts, saves every 10 min if changed, and saves on stop. A feed
  reset (journal id changed, wrapped, deleted, malformed record) triggers a full rescan on that
  thread while the old snapshot keeps serving. The simulated-wrap test is still Phase 5.
- **Persistence:** format unchanged (`FORMAT_VERSION` 1). Only compacted bases are saved, with
  `next_usn` = the journal position they reflect (`persist::save_with_meta`).
- **CLI:** elevated `search` catches up from the journal in memory before searching, and saves only when
  the catch-up left ≥ 50k changes or forced a rescan. Unelevated, it says results may be stale. `watch`
  keeps volumes live until Ctrl+C, optionally re-running a query and printing what entered or left the
  results, and saves on exit.
- **Measured** (synthetic 2M index, 8 threads, `cargo bench -p fastfind-core --bench latency`): applying
  1k / 10k / 50k changes takes 0.6 / 4.6 / 23–24 ms, and publishing a snapshot 0.04 / 0.2–0.3 / 0.7–1.1 ms. The first
  query after a 50k-change publish takes 69 ms (it builds name keys), then p50 8 ms. With ≤ 10k changes it is no
  slower than the base alone (5.5–6.5 ms). Compaction takes 270–310 ms.
- **Measured on real drives** (this dev machine, Windows 10 19045, 5 NTFS volumes, 1.66M entries, elevated,
  release build, 2026-12-16):
  - Warm start, `fastfind search invoice --limit 3`, with a day-old index (C: caught up 232,709 journal records
    = 79,586 changes in 522 ms): ready in 615 ms, process wall 656 ms. Repeat runs (same backlog, warm page
    cache): catch-up 116–255 ms, ready in 289–426 ms. Without catch-up (`--no-update`): ready in 73 ms.
  - The catch-up above was not saved: it left fewer than 50k changed entries in the delta, so each `search`
    re-applies it. `watch` (and the Phase 4 GUI) keeps it live and saves it; a CLI-only user re-pays ~0.1–0.5 s until then.
  - Visibility (`cargo test -p fastfind-ntfs --release --test live -- --ignored --nocapture`, two runs):
    create 5–271 ms, rename 246–254 ms, folder + file create 255–263 ms, folder rename seen through a `path:`
    query 278–292 ms, delete 234–241 ms. Worst 292 ms (target ≤ 1 s). Dominated by the 250 ms poll interval.
  - Full re-index after the `$Extend` fix: 1,678,326 entries in 5.79 s wall (C: 1.34M in 5.15 s).

---

## 6. Persistence

Location: `%LOCALAPPDATA%\fastfind\index\<volume-serial>.ffidx`, resolved with
`SHGetKnownFolderPath(FOLDERID_LocalAppData)`. Files are written to `*.tmp` and then renamed over the
old one, so a crash never leaves a half-written index. The base and delta are compacted before
saving. Saved on exit, every 10 minutes if changed, and after a re-index.

### Format — recommended (D2): versioned header + raw POD sections, read with `bytemuck`

```
Header (64 B): magic "FFIDX\0\0\0", format_version u32, flags, volume serial u64,
               journal_id u64, next_usn i64, counts, section table offset
Section table: [{ kind, offset, len, xxh3_64 }]   — entries, names, folded, seq, rec_to_idx, name_rank
Sections:      8-byte aligned raw little-endian arrays
```

Load = one sequential read per section into an aligned `Vec`, a checksum check, then a
`bytemuck::cast_slice`, all in safe code. Expected warm start for 2M entries: ~150 MB read from
SSD/page cache plus xxh3 at >10 GB/s, so **~100–300 ms** *(est.)*. Then catch up from the journal.
A version mismatch or bad checksum means "ignore the cache and re-index". Nothing is migrated.

Alternatives (see D2): `rkyv` + mmap gives near-zero load but tighter coupling to rkyv's
format and validation macros. `bincode` decodes field by field, so it's slower for millions of structs.

---

## 7. Search engine

### Query language

```
query   := orterm (WS orterm)*          # space = AND
orterm  := unary ('|' unary)*           # | binds tighter than space:  a b|c  ==  a AND (b OR c)
unary   := '!' unary | '(' query ')' | atom
atom    := modifier? (word | "quoted phrase")
modifier:= ext:  path:  folder:  file:  drive:  regex:  ww:  case:
```

- Default atom: case-insensitive substring on the name.
- If the atom contains `\` it matches against the full path (Everything-style).
- `ext:rs;toml` checks extensions. `folder:` / `file:` filter by type, alone or with a term.
  `drive:c` filters by volume.
- Modes switched per query (CLI flags / GUI toggle): **substring** (default), **whole word**,
  **glob** (`*` `?`, whole name, compiled to `regex::bytes`, with fast paths for `*.ext` and
  `prefix*`), **regex**, **fuzzy** (`nucleo-matcher`, ranked by score).

### Execution

1. Parse → AST → plan. Pick the most selective literal substring term as the **driver**.
2. Driver scan: split the `folded` arena into ~64 KiB chunks aligned to NUL boundaries, run
   `memmem::Finder` over them in parallel with rayon, and map each hit offset to its entry by binary
   search on `name_off` (entries are in arena order). The NUL separators stop matches from
   crossing names.
3. Check the remaining AST nodes on each candidate. Then apply delta rules: drop tombstoned
   entries, re-check overridden ones against their new name, and scan `added` names (small) too.
4. Queries with no literal (pure regex/fuzzy/`folder:`) do a parallel per-entry scan.
5. `path:x` without `\`: compute the set of directories whose path contains `x` with one memoized
   pass over directories (a directory matches if its name or any ancestor's name matches), then
   filter entries by parent. With `\`: build full paths for **directories only** (~10–15% of entries)
   and test those.
6. **Cancellation:** each query gets an `Arc<AtomicBool>`. It is checked between chunks, so a new
   keystroke stops the old query within one chunk (<1 ms *(est.)*).
7. **Streaming:** matched indices go back in batches over a `crossbeam-channel`. The final result is
   a `ResultSet { snapshot, ids }`.

### Sorting

- **Name:** by the presorted `name_rank` (u32 compare). Delta entries compare by name.
- **Path:** build paths for the result set and sort. Result sets over 1M are capped (configurable).
- **Size / Modified:** not stored (§8). Sorting fetches metadata for the whole result set on a
  thread pool, with progress. It's refused or capped above a threshold (default 100k results) with
  a clear message. Revisit if raw `$MFT` reading lands.

### Performance targets and expectations

- Target (from the brief): substring p50 < 30 ms, p99 < 100 ms on a 2M-entry synthetic index.
- Expectation *(est.)*: the folded arena is ~50 MB. memmem runs at several GB/s per core, over 8
  threads, so a single-term scan should take a few ms, and result collection plus ranking dominates.
  Regex over 2M short names: ~30–80 ms across 8 threads *(est.)*. Fuzzy: highest cost, mitigated
  by the ASCII fast path and top-k selection.
- The criterion bench (Phase 2) uses a seeded generator that builds a realistic tree (depth
  distribution, a word list, extension frequencies), so results are reproducible.

### As built in Phase 2 (deviations and details)

- **Driver choice:** every positive top-level AND child may offer literals: substring/word/glob parts,
  `ext:` (as `.ext`), an OR of such terms (scanned as a union), and regex prefix/suffix literals
  extracted with `regex-syntax`. The most selective one is scanned with memmem. A case-insensitive
  substring driver isn't re-checked on its hits.
- **Path sort** = folder path, then name (Everything's Path column). Folder order is computed in O(n)
  as a depth-first walk with siblings in name order, cached per index. Folders unreachable from the
  root sort last.
- **Folder-path table** (`paths::DirPaths`) is built on the first `path:` query or path sort and cached
  per index: ~100 ms and ~116 MiB on the synthetic 2M index (400k folders).
- `regex:` patterns containing spaces, `|` or parentheses must be quoted: `regex:"(a|b)\d"`.
  `ext:` matches files only. For whole-word matching, `_` and punctuation separate words.
- **Deferred:** result streaming over a channel moves to Phase 4, where the GUI consumes it. Sorting by
  size/date needs the lazy metadata of §8 and arrives with it.

---

## 8. Size and date (lazy)

USN enumeration doesn't provide size or file timestamps. For visible rows only, `fastfind-ntfs`
opens the file with `OpenFileById(volume_handle, FRN, FILE_READ_ATTRIBUTES, share all)` and reads
`FILE_BASIC_INFO` + `FILE_STANDARD_INFO`. This works for paths >260 chars and never reads file data.
Results are cached in a small LRU keyed by (volume, FRN, seq). Fallback-walker volumes get size and
date for free from `FindFirstFileExW` data, so they store it.

---

## 9. Fallback path

Used for non-NTFS volumes, volumes without a USN journal, and any NTFS volume when not elevated.
`jwalk` parallel walk (does not follow reparse points). `ignore` was rejected because its gitignore
semantics are wrong for a file finder. Live updates for fallback volumes use
`ReadDirectoryChangesW` (Phase 5). If that's unavailable, they're periodic rescans. The CLI `stats`
command and the GUI status bar list each volume with its method, e.g.
`D:  fallback walk (not elevated) — slower, updates every N min`.

### As built in Phase 5 (deviations and details)

- **Walker** (`ntfs::walk`), not `jwalk`. It calls `FindFirstFileExW` (`FindExInfoBasic`, `LARGE_FETCH`) on
  `\\?\` paths, listing each folder into one buffer, so there is no per-entry allocation (a project
  rule). `jwalk`/`std::fs` allocate a path per entry. The walk is breadth-first, one tree level at a time,
  with the folders of a level listed in parallel on a **per-walk** rayon pool. A shared pool let threads
  blocked on HDD seeks starve the SSD walk: walking all five drives cold, C: took 472 s, against 7.3 s warm.
  Name-surrogate reparse points (junctions, symlinks, mount points) are indexed but not descended into;
  others (OneDrive placeholders) are. Entries get synthetic ids counting up from 2 (root id 1), with
  sequence number 0.
- **Method per drive** (`ntfs::index_drive`): MFT if NTFS and elevated; otherwise walk, with the reason
  shown ("not elevated", "FAT32 has no MFT", "no USN journal (fastfind does not create one)", "MFT scan
  failed: …"). The reason is not persisted (no format change); `ntfs::method_label` derives it again
  from the saved file system name, method and current elevation.
- **Live updates for walked drives.** `ReadDirectoryChangesW` on the root (`FILE_LIST_DIRECTORY`,
  overlapped, cancelled and drained before its buffer is freed) only sets a "changed" flag: walked
  entries have no stable ids, so individual notifications could not be applied. `core::RescanFeed`
  turns the flag into a `FeedStatus::Reset`, and `Updater` rescans as it does after a journal wrap. It
  rescans at most every 30 s, or 10× the last walk time, whichever is longer. If the watcher cannot
  start, it rescans every 30 min. Sizes and dates are not stored for walked drives (that would change
  the format); the GUI reads them per row as for MFT drives.
- **Where each method runs.** CLI `index` walks when unelevated (it used to refuse). `stats` lists every
  fixed drive with its method, including drives with no index. `watch` keeps walked drives current
  without elevation, and skips MFT drives when unelevated. The GUI: walked drives go live by rescanning;
  drives without an index are walked when unelevated and MFT-scanned when elevated; a walked NTFS drive
  is MFT-scanned once the GUI runs elevated.
- **Journal-wrap recovery** is tested without a live volume (`core/tests/journal_reset.rs`). A fake volume
  and feed lose the changes made while the journal "wraps", then report a reset. `Updater` and
  `LiveVolume` must rescan, equal the true tree, continue applying changes from the rescan's position,
  and save a file that loads back equal. `ntfs::resume_check` (journal recreated / wrapped / ahead /
  no position) is a pure function with unit tests.
- **CLI catch-up save:** `search` now also saves after a catch-up that applied changes and took ≥ 100 ms,
  so the next search does not repeat it (Phase 3 gap).
- **Release profile:** `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`. Binaries: CLI 4.2 → 2.9 MB,
  GUI 18.8 → 13.6 MB. Speed is unchanged within noise: the CLI on the real index, unlimited, three
  alternating runs, p50 empty query 59.7–61.6 ms vs 60.0–62.7 ms for the old settings. Full release
  build: 311 s.
- **Measured** (unelevated, warm cache, release): walk of all five drives 7.3–9.4 s (C: 1.30M entries in
  8.0–9.4 s, 134 folders unreadable, against 1.34M entries from the MFT). A new file on walked C:
  appeared in `watch` after 32.8 s (30 s spacing + walk). GUI with all five drives walked: worst UI-thread
  frame 5.2 ms, keystroke to results p50 16.5 ms. A cold walk with per-drive pools was not measured: the
  cache could not be emptied without elevation.
- **Slow MFT scan in the GUI, investigated (not a fastfind problem).** In one elevated GUI run, C: took 146.6 s
  to scan while replacing a walked index, and the HDD drives were slowed by a similar factor
  (F: 4.0 s vs 0.15 s). A re-run with the scan instrumented (time inside `FSCTL_ENUM_USN_DATA` vs parsing,
  logged per 32 ioctls) did not reproduce it:
  - CLI, C: alone, three runs: 2.96–3.19 s (ioctl 2.47–2.65 s).
  - GUI replacing the same walked C: index, window idle (`--exit-when-ready`): 3.60 s (ioctl 2.96 s).
  - The same with the benchmark's constant repaint: 3.63 s.

  The slow run started 25 s after Microsoft Defender installed a security intelligence update and changed its
  configuration (event log, 11:15:37). The likely cause is system-wide disk contention right after that
  update. This is inferred from the timing, not proven.

---

## 10. Interfaces

**CLI (`clap`)**
```
fastfind index  [--drive C] [--all]                 # prints entries, time, method per volume
fastfind search <query> [--regex|--glob|--fuzzy|--word] [--limit N] [--sort name|path|size|date]
                [--json] [--drive C]
fastfind stats                                       # entries, bytes/entry, RSS, journal state
global: --verbose (debug), -q, RUST_LOG respected
```
`--json` emits one JSON object per line (path, name, is_dir, plus size/mtime when requested) for
streaming into other tools.

**GUI (eframe/egui), Phase 4.** Search box at the top, then a virtualized table (`egui_extras::TableBuilder`
`body.rows`, only visible rows built) with Name / Path / Size / Modified. Enter → `ShellExecuteW
"open"`, Ctrl+Enter → `explorer /select,`, right-click → copy path / copy name. Searching runs on a
worker thread, and the UI thread only reads the latest `ResultSet`, so the UI never waits on a query.
System fonts (Segoe UI plus a CJK fallback such as Microsoft YaHei/Yu Gothic) are loaded at startup,
because egui's bundled fonts lack CJK. The global hotkey (`global-hotkey` crate) is optional.

### As built in Phase 4 (deviations and details)

- **Threads.** UI thread; `fastfind-search` worker; `fastfind-startup` (load, catch-up, scans); one
  `fastfind-live-X` per live volume; `fastfind-meta` (sizes and dates). The UI thread sends a request
  over a channel, sets the shared cancel flag, and each frame reads the latest `ResultSet` from an
  `ArcSwap`. A result holds the snapshots its hits point into, so paths stay valid while volumes change.
  The worker keeps only the newest request, and re-runs it on live changes at most every 300 ms.
- **Startup.** Saved indexes are searchable as soon as they load. When elevated, each volume then catches
  up from its journal (`Updater::from_shared`, so the loaded base is not copied) and goes live; fixed NTFS
  drives without an index are scanned and saved. Unelevated, the status bar says how old each index is,
  with a "Restart as administrator" button (`ShellExecuteW "runas"`, passing the current query).
- **Table.** All hits are kept (no limit): the table is virtualized, and the empty query lists every entry.
  Name and Path headers sort (click again to reverse; reversing only flips the row mapping). Size and
  Modified are read for visible rows only, on `fastfind-meta`, with `GetFileAttributesExW` on the
  `\\?\` path, *not* `OpenFileById` as §8 planned: it needs no handle and no volume access, and works
  unelevated. Answers are cached by path and re-read when the data changes. Sorting by size or date is
  not offered (it would need them for every entry; Phase 6 raw `$MFT`).
- **Keys.** Arrows, PageUp/PageDown, Ctrl+Home/End move the selection while the search box keeps focus;
  Enter opens, Ctrl+Enter shows the file in Explorer (`explorer /select,`), Escape clears, F12 shows
  frame times. Right-click: Open, Open containing folder, Copy full path, Copy name. Double-click opens.
- **Fonts.** Segoe UI is loaded at startup (one file, about 1 MiB). CJK and other scripts use eframe
  0.38's on-demand system-font fallback instead of loading YaHei/Yu Gothic up front (about 20 MiB).
  Measured: typing 文档 caused no slow frame.
- **Renderer.** wgpu with the OpenGL backend, falling back to Direct3D 12 in a fresh process when OpenGL
  cannot start (winit allows one event loop per process). `WGPU_BACKEND` overrides. On the dev machine:
  egui's `glow` renderer could not start ("GDI Generic" OpenGL 1.1 pixel format); wgpu's default order
  picks Vulkan first, and the outdated Intel Vulkan driver crashed with heap corruption (0xC0000374);
  Direct3D 12 works but adds about 250 MiB and starts slower (numbers below).
- **Search engine change.** With several volumes, name sort used to re-sort all hits with string
  comparisons. Each volume's hits are already sorted, so they are now merged: a k-way merge, run in
  parallel over key ranges cut at evenly spaced keys of the largest run. Path sort just concatenates
  volumes in drive order. Measured with the CLI on the real 1.68M-entry index (5 volumes, unlimited,
  name sort, `--repeat 10` p50): empty query 554 → 56 ms, `e` 429 → 51 ms, `i` 245 → 35 ms,
  `windows\` 115 → 19 ms. A test checks the merge against a full sort. Single-volume search did not slow
  down: on the synthetic latency bench, a 1-character query has p50 31.0–31.5 ms, against 33.9 ms for the
  Phase 3 commit re-run on the machine the same day; unlimited path sort is 80–84 ms against 104 ms.
- **Measured** (`fastfind-gui --bench-typing <file>`): a 121-step script typed at 10 keys/s through egui's
  normal input path, covering the queries `report`, `e`, `windows\system32 ext:dll`, OR/NOT, a glob, a regex
  (invalid while being typed), the empty query, PageDown and Ctrl+End over about 1.2M rows, and 文档. Release
  build, Intel UHD 630, OpenGL, 60 Hz. Real index (1.68M entries, 5 volumes, unelevated), three runs:
  - UI-thread time per frame (`ui()`): p50 0.76–0.83 ms, p99 2.7–3.4 ms, max 3.9–6.1 ms. No frame over 16 ms.
  - eframe `cpu_usage` (UI + tessellation + paint): p50 3.0–3.3 ms, p99 10.5–11.8 ms. 1–2 frames per run
    over 16 ms: the first paint before any key (50–56 ms), and one 19 ms frame when Escape shows all 1.68M rows.
  - Keystroke to results on screen: p50 32 ms (two 60 Hz frames), p95 64–65 ms, max 95–123 ms.
  - First frame 120–146 ms after launch. Saved data searchable after 192–225 ms. Working set 317–320 MiB
    (index 127 MiB).
  - Direct3D 12 on the same machine: first frame 690 ms, 534 MiB working set, worst frame 54 ms.
  - Synthetic 2M index (single volume): `ui()` max 12.7 ms, keystroke to screen p50 33 ms, max 189 ms
    (on `windows\`, a full-path term).
- **Elevated GUI** (verified after Phase 5, `--bench-typing` run as Administrator). On the real index, C: caught
  up 289,781 journal records (114,788 changes) in 884 ms, and all five drives went live; the data was ready
  1151 ms after launch; keystroke to results p50 17.3 ms; one UI frame of 21.7 ms. On a walked scratch index,
  all five NTFS drives were MFT-scanned and went live. C: took 146.6 s there, against 5.2 s for the same scan
  in Phase 3. The UI kept running at 60 fps throughout (worst frame 5.1 ms). Not reproduced: see Phase 5.
- **UI refinements** (from window captures):
  - Matched text is highlighted in names, and in the folder column for path terms (`gui::highlight`: a loose
    reading of the query, display only, with unit tests).
  - Painted folder and file icons; a brighter folder column; a right-aligned Size header.
  - A clear (✕) button, and the query in the window title.
  - "searching…" in the status bar when a query has been out for more than 120 ms.
  - Drives with the same status share one status-bar label.
  - New results scroll to the top (they kept the previous query's scroll offset).
  - The context menu was checked in a capture.
  - Cost: the worst UI-thread frame stayed under 16 ms (6.1–12.0 ms over four runs); eframe frames over
    16 ms went from 1–2 to 1–5 per run, and p99 from 10.5–11.8 ms to 12.1–14.2 ms.
- **Visual theme** (`gui::theme`): a palette for dark and for light mode, following the system setting
  (`FASTFIND_THEME=light|dark` overrides). It gives a rounded search field with a magnifier and an accent focus ring;
  14 pt body text with 26 px rows and no grid lines; a quiet header; dimmer metadata; filled mode and case
  controls; status chips with a coloured dot (live, walked, saved, busy, failed); a filled "Restart as
  administrator" button; and a drawn empty state. Both modes were checked in captures. Cost (one run each,
  dark/light): worst UI-thread frame 7.8/6.5 ms, none over 16 ms; eframe p99 13.1/11.1 ms; the worst frame while
  typing 20–23 ms (the first paint, 58 ms, comes before any key).
- **Shell icons and theme switch.**
  - Rows show the Explorer icon. File types use `SHGetFileInfoW` with `SHGFI_USEFILEATTRIBUTES` (no disk
    access), cached once per extension. `.exe`, `.lnk`, `.ico`, `.url`, `.appref-ms`, `.cpl` and `.scr` use
    their own icon (read from the file), cached per path (up to 4000). Folders use the shell folder icon.
  - Icons are decoded to RGBA (`ntfs::icons`, with the mask used for alpha in old icons) on one background
    thread (COM STA). Concurrent shell calls from two threads sometimes returned no icon. Until an icon
    arrives, the drawn glyph shows.
  - Textures are uploaded on the UI thread, at most 8 per frame. Without that cap, the burst of new types
    after Escape (the empty query) made frames of 28–31 ms; with it, the worst frame while typing is 20 ms
    again (two runs: eframe p99 9.5–12.3 ms; one UI-thread frame of 16.7 ms).
  - A sun/moon button switches between light and dark mode. The choice is saved in
    `%LOCALAPPDATA%\fastfind\gui-settings.txt`; `FASTFIND_THEME` overrides it.
- **Second polish round.** Matches in names sit on a small rounded tag (colour only in the folder column: tags
  on every row were too busy). The selected row has an accent bar. Headers are small, upper-case and
  letter-spaced. Size units and times are fainter than the numbers and dates. The search field glows when
  focused. The status bar says "results"/"items" and shows key hints (Enter, Ctrl+Enter, Esc) when there is
  room. The scroll bar is slim. The window has its own icon (drawn in code, `theme::app_icon`), and the native
  title bar follows the theme (`ViewportCommand::SetTheme`; checked in a screen capture of the window frame).
  Release build, four runs: worst UI-thread frame 7.2–9.8 ms, none over 16 ms. Frames over 16 ms including
  paint: 0, 12, 12 and 1 of about 1,100 per run (3–6 before this round); the spread between runs is unexplained.
- **Windows 11 layout** (chosen by the user from a clickable prototype). This replaces the earlier dark-blue theme.
  - Look: Windows palette in light and dark (grey window, white or dark-grey content card, accent `#005FB8` /
    `#60CDFF`), 4 px control and 8 px card corners, bordered buttons, a text box with the accent underline on
    focus, 32 px rows without stripes, and the selection pill.
  - Left pane: the drive list ("All drives" plus each drive with its volume label and index state). Picking a
    drive restricts the search to that volume's snapshot (`Request::drive`).
  - Filter tabs: All, Folders, Documents, Pictures, Code. A tab appends a term to the typed query
    (`( typed ) folder:` or `( typed ) ext:…`). They are disabled for Regex and Fuzzy, where the whole query is
    one pattern.
  - Right pane: details of the selected item (32 px shell icon, name, type, location, size, date) with Open,
    Open file location and Copy path.
    With nothing selected it shows an overview instead of a blank strip: before a search, clickable query
    examples (scrollable); with results, the count, search time, folders vs files (counted once per result
    set, only up to 200,000 hits) and hits per drive with bars.
  - The side panes hide below 760 px (drive list) and 1040 px (details) of window width; not exercised in a run.
  - The native title bar is kept (snap, resize), so the search box sits under it, not inside it as in the
    prototype. Its title is always "fastfind" (it briefly showed the query, which read as a bug).
  - The search row is 22 px high inside the field, with no text-edit margin, so the magnifier, the text and
    the hint share one centre line (the hint used to sit above the icon in a 42 px field).
  - Release build, three runs: worst UI-thread frame 6.6–10.5 ms, none over 16 ms; 1–6 frames over 16 ms
    including paint, of about 1,240 per run; keystroke to results p50 19 ms.

---

## 11. Elevation — options (D1)

| Option | UX | Effort | Security notes |
|---|---|---|---|
| (a) manifest `requireAdministrator` | UAC prompt **every launch**. Can't silently auto-start at login (needs a Task Scheduler workaround). | Low | Whole GUI runs as admin, so a larger attack surface. Drag-drop from Explorer is blocked by UIPI. |
| (b) elevated service + unelevated UI over a named pipe | Best: one UAC at install, instant search forever, index always current. | High: service install/uninstall, pipe protocol, versioning. | MFT enumeration **bypasses ACLs**, so the pipe must be ACL'd to the installing user or admins. Otherwise any local user can list every file name. |
| (c) fallback walk when unelevated | No prompts. Slow first index, weaker live updates. | Medium (needed anyway for non-NTFS) | Only sees what the user can list. Safe. |

**Recommendation:** ship v1 as **`asInvoker` + elevate on demand + (c)**. The app starts unelevated and
uses cached index and fallback. When the user clicks *"Enable fast NTFS indexing"*, it relaunches
itself elevated (`ShellExecuteW "runas"`), and the CLI says "run from an elevated terminal". The
index/search engine sits behind a `SearchBackend` trait from day one, so (b) can be added later
(Phase 6) without touching the GUI. This avoids a UAC prompt on every launch, and it avoids building
a service before the core is proven.

---

## 12. Crates

| Crate | Use | Why |
|---|---|---|
| `windows` | all Win32 | required by the brief, official |
| `clap` (derive) | CLI | standard |
| `anyhow` / `thiserror` | errors (bins / libs) | per quality bar |
| `tracing`, `tracing-subscriber` (env-filter) | logging | per quality bar |
| `rayon` | parallel scans | work-stealing, cheap chunk parallelism |
| `memchr` | memmem / memchr | SIMD substring search |
| `regex` (bytes API) | regex + glob modes | linear time, works on WTF-8 bytes |
| `nucleo-matcher` | fuzzy | fast, ASCII fast path, used by Helix |
| `arc-swap` | snapshots | lock-free reads (§5) |
| `parking_lot` | small internal mutexes (LRU, state) | faster, no poisoning |
| `crossbeam-channel` | result streaming | bounded, select |
| `bytemuck` | POD casting for persistence | safe zero-copy casts |
| `xxhash-rust` (xxh3) | section checksums | very fast |
| `jwalk` | fallback walk | parallel, simple |
| `serde`, `serde_json` | `--json` output, fixture expectations | standard |
| `criterion` (dev) | benches | statistically sound |
| `tempfile` (dev) | integration tests | temp dirs |
| `eframe`, `egui_extras` | GUI | per project settings; immediate mode fits streaming results |
| `global-hotkey` (opt.) | hotkey | optional |

Versions are pinned to the latest stable at the start of Phase 1 and recorded in `Cargo.lock`.

---

## 13. Testing strategy

- **USN parsing:** real buffers captured with a hidden `fastfind debug capture-usn --dir <tmp>`
  command (needs admin, run once), stored as `tests/fixtures/*.bin` with expected JSON. Hand-built
  buffers cover edge cases: truncated record, zero `RecordLength`, V3, unpaired surrogate, V4 skip.
- **Path reconstruction:** synthetic trees covering out-of-order parents, orphans, cycles, deep nesting.
- **Delta/apply:** create → rename → move dir → delete sequences, FRN reuse with a new sequence number,
  and a property test comparing base+delta against a from-scratch rebuild (`proptest`, dev only).
- **Query parser:** table tests for precedence, quoting, modifiers.
- **Search correctness:** every mode checked against a naive reference implementation on random indexes.
- **Integration (`#[ignore]`, admin):** create, rename and delete a file in a temp dir and assert it's
  visible in search within 1 s.
- **Persistence:** round-trip, corrupted checksum, wrong version.

---

## 14. Risks

1. **Elevation friction.** Fast path needs admin (D1).
2. **Journal absent on secondary volumes.** Creating it would change volume metadata (D5).
3. **ACL bypass / privacy.** The MFT exposes all names. That's fine single-user, but it matters for (b).
4. **Alternate data streams** are not listed. (Hard links: every name is listed since §19.)
5. **No size/date in USN data.** Sorting large sets by size/date is expensive (§7, §8).
6. **Case-folding gaps.** Length-changing folds, Turkish i (§4).
7. **Compaction memory spike.** About 2× one volume's base, briefly.
8. **Toolchain.** Rust and MSVC weren't installed on this machine. MSVC Build Tools needs a UAC
   approval from you.
9. **Benchmark comparability.** This box has 8 logical CPUs. Numbers are reported with the hardware.
10. **ReFS.** It may support USN enumeration with V3 records. v1 treats it as fallback and tries it in Phase 5.

---

## 15. Phase plan

| Phase | Deliverable | Acceptance |
|---|---|---|
| 0 | SPEC.md and project rules | approved |
| 1 | workspace, `ntfs` enum + parser, `IndexBuilder`, path rebuild, CLI `index`/`search` (substring), `debug capture-usn` | `fastfind index` on C: prints count + time (measured, elevated). `search` gives correct full paths. Parser + path tests on fixtures. Memory per entry measured. |
| 2 | query parser, all modes and filters, cancellation, sorting, synthetic generator, criterion bench | p50/p99 reported for substring on 2M (target <30/<100 ms), plus the other modes |
| 3 | delta + arc-swap, journal thread, compaction, persistence, warm start | warm start <1 s measured. Create/rename/delete visible in ≤1 s (ignored integration test). |
| 4 | egui GUI | no visible stalls while typing (frame time logged; target <16 ms on the UI thread) |
| 5 | fallback walker + RDCW, multi-volume, journal-wrap recovery, release profile, README | all volumes listed with method. Wrap simulated in tests. |
| 6 (opt.) | service backend (b), sizes and dates from MFT records | decided later (hard links done, §19) |

---

## 16. Decisions for you

| # | Decision | Recommendation |
|---|---|---|
| D1 | Elevation model | `asInvoker` + elevate on demand + fallback; service later (§11) |
| D2 | On-disk format | Versioned header + raw POD sections via `bytemuck` (§6). Alternatives: rkyv+mmap, bincode. |
| D3 | Name encoding | WTF-8 arenas with length-preserving case fold (§4) |
| D4 | Concurrency | immutable base + delta via `arc-swap` (§5) |
| D5 | Volumes with no USN journal | **do not** create one (stays read-only); use fallback and say so in the UI |

---

## 17. Security review (after Phase 5)

An independent read-only audit of the whole workspace (threat model: the app often runs elevated; attackers are
other local users, unelevated programs of the same user, hostile file names, crafted index files, hostile
arguments and environment). Each finding was checked against the code before it was fixed.

**Fixed, with tests**

| Finding | Fix |
|---|---|
| An elevated window started search results with the administrator token (`ShellExecuteW` from the process). Another user could plant a file that sorts first for a likely query. | When elevated, `open_path` hands the request to the desktop shell (`IShellWindows` → desktop view → `IShellDispatch2::ShellExecute`), which starts it as the logged-on user. If the hand-off fails, nothing is opened. "Open file location" goes the same way. |
| Enter opened row 0 with nothing selected, and a live refresh could shift another file under the selected row. | Enter acts only on the highlighted row. On a refresh the selection follows the file's path (searched ±64 rows) or is cleared. |
| A crafted `.ffidx` with valid checksums could hang the literal scan with unbounded memory growth (bytes between names), panic it (bytes before the first name), or blow up the folder-path table (parent cycles). | `persist::validate` now requires: root entry at offset 0 with no parent; names contiguous with nothing between or after them; no NUL inside a name; names ≤ 765 bytes; no self-parent and no parent cycle; drive is a letter. `find_literal` can no longer loop or underflow even on a malformed arena. The folder-path arena is capped at 1 GiB. |
| A scan of a live volume can itself produce a parent cycle (a folder read, moved, then its new parent read). | `IndexBuilder::finish` and `compact` detach one entry of any cycle, so a built index always loads. |
| Section sizes, file count and thread count in the loader came from the files. | Sections ≤ 16 GiB with fallible allocation; at most 64 index files, loaded 8 at a time; a file must be named for its volume, one per drive. The builder's record map allocates fallibly. |
| Elevated writes into `%LOCALAPPDATA%\fastfind` could be redirected (junction, predictable temp name, `FASTFIND_INDEX_DIR`). | Elevated: `FASTFIND_INDEX_DIR` is ignored; the folder and its parent must not be reparse points; the temp file is created with `create_new` under an unpredictable name; no settings or log file is written. |
| `explorer.exe /select,"path"` was built unescaped and started by bare name. | Paths with `"` or control characters are refused before any shell call; Explorer is started by its full path from the Windows folder. |
| An elevated window read icons out of result files (shell icon handlers, shortcut icons on network paths). | Elevated: type icons only, never the file's own. |
| Query nesting was unbounded (stack overflow on `!!!!…`). | Depth ≤ 64 and length ≤ 8192 bytes, as a syntax error. |
| "Restart as administrator" sent `--query` and the text as two arguments. | Sent as `--query=<text>`. |
| `WGPU_BACKEND` was honoured when elevated (Vulkan crashed here). | Ignored when elevated. |
| The watcher's `OVERLAPPED` was reachable through Rust references while the kernel wrote to it. | Touched only through one raw pointer. |
| The CLI printed names raw. | Control characters are replaced in plain output (JSON already escapes). |

Tests added: crafted indexes are rejected (11 cases); 400 random corruptions of an index, each loaded and
searched every way, never panic or hang; 6,000 corrupted USN buffers never panic; parser limits; shell path
refusal; a concurrency stress test (four searching threads against a volume changing and compacting).

**Open, by design or awaiting a decision**

- **Other users of the PC and the index** (decided: moved). Indexes built elevated now live in the protected
  store, `%ProgramData%\fastfind\index` (`ntfs::store`): owner Administrators, protected DACL with SYSTEM and
  Administrators full control and read-only access for the user who built it. That user's unelevated programs
  can read it (which is how the unelevated window works, D1) but cannot create, change, delete or rename
  anything in it; other users cannot read it. Indexes built unelevated (folder walks) stay in the user store,
  `%LOCALAPPDATA%\fastfind\index`. An elevated process loads only the protected store; an unelevated one loads
  it first, then the user store for volumes it does not hold. Because any user may create folders under
  `%ProgramData%`, the store is trusted only if it and its parent are real folders (not reparse points) owned by
  Administrators or SYSTEM; otherwise an elevated process refuses it and an unelevated one ignores it.
  Verified on this machine: `icacls` shows exactly those three entries on the folders and inherited on each
  file; from an unelevated shell, creating, appending, deleting and renaming in the store were all denied; the
  unelevated CLI read the protected store first and loaded in 127–136 ms.
  Remaining by design: the user who built the index can read every file name in it without elevation. If the
  elevation is done with a different administrator account, the standard user gets no read access and their
  unelevated window falls back to its own walked index.
- **UAC is not a security boundary between a user's own programs.** A program already running as the user can
  replace `fastfind-gui.exe` before "Restart as administrator" if the binary sits in a user-writable folder.
  Install it in a folder only administrators can write.
- **Regex terms** compile with the `regex` crate's default size limits; matching is linear-time.
- **Record numbers** up to 2^34 are accepted from a volume; the map is allocated fallibly.
- **Verified on this machine:** a script opened with `open_path` from an elevated process (High Mandatory Level)
  ran at Medium Mandatory Level (`examples/open_check.rs`, `whoami /groups` in the opened script).

### Performance work in the same pass

- Stage timing showed that merging results across drives took 28–39 ms of a ~60 ms search: the k-way merge
  compared names from scattered memory. A first attempt (a rank bitset per volume) gave nothing and was dropped.
- Now the engine caches the name order of all entries across the searched volumes (`GlobalOrder`: 12 bytes per
  entry, rebuilt when a base changes; the first search after that pays ~45 ms once). Large results set one bit
  per match and are read back in order: no comparisons and no merge. Entries changed since the base are placed
  by binary search.
- Real index (1.72M entries, 5 volumes), unlimited, sorted by name, old and new builds alternated three times
  (p50): every entry 60.3–61.7 → 24.7–26.2 ms; `e` 55.6–56.8 → 30.4–32.9 ms; `i` 40.0–40.5 → 23.0–25.7 ms;
  `re` 15.9–17.6 → 10.6–11.9 ms; `windows\` 20.2–25.2 → 16.6–16.9 ms. With a limit of 1000 and for `report`:
  unchanged. GUI typing benchmark: keystroke to results p95 68 → 44–46 ms, max 100–286 → 67–68 ms.

## 18. Packaging

- The exe files link the C runtime statically (`.cargo/config.toml`, `+crt-static`), so a target PC needs
  no Visual C++ Redistributable.
- `installer\build.ps1` builds the programs, then `crates/setup` with `FASTFIND_PAYLOAD_DIR` pointing at
  them, and writes `dist\fastfind-<version>-setup.exe` and a portable zip.
- **Setup program** (`crates/setup`, replaces the earlier IExpress + PowerShell installer, whose admin prompt
  named "Windows PowerShell"). One exe holding both programs (deflate-compressed by `build.rs`, unpacked and
  length-checked at install: 8.0 MB, was 17.3 MB uncompressed). Its
  manifest requests administrator rights, so the prompt names the setup file, with its icon and "fastfind
  Setup" description. It writes `Program Files\fastfind` (writable by administrators only, which the
  elevation model in §17 relies on): the two programs, the README and a copy of itself as `uninstall.exe`;
  then an all-users Start menu shortcut (`IShellLinkW`) and the "Apps & features" entry (HKLM, 64-bit view).
  Folder locations come from known folders. On success it opens fastfind through the desktop shell, so the
  app runs as the normal user, and shows no message box. Errors use a message box.
- It writes the window app first: if fastfind is running that fails, and setup stops before changing
  anything else. It refuses a program folder that is a link.
- `uninstall.exe --uninstall` asks once, then removes the programs (the window app first, so a running app
  stops it before anything is removed), the shortcut, the registry entry and fastfind's data folders
  (`%ProgramData%\fastfind`, `%LOCALAPPDATA%\fastfind`) with `remove_dir_all`, which does not follow links.
  It cannot delete itself while running, so a hidden `cmd /c ... rd /s /q` removes the folder 2 s later.
- `--quiet` on either: no message boxes, does not open the app, exit code 0 or 1.
- Setup restricts later DLL loads to System32 (`SetDefaultDllDirectories`), since it usually runs from a
  downloads folder with administrator rights. Its static imports are system DLLs.
- The project's read-only rule applies to the search tool; this crate is the documented exception and
  writes and deletes only the items above.
- Tested on the dev machine (Windows 10 19045): setup refuses while fastfind runs (nothing changed);
  install writes 4 files, shortcut and entry, removes the old `uninstall.ps1`, and opens the app unelevated;
  uninstall refuses while the app is open (nothing removed), otherwise removes all six items; reinstall works.
- Not done: code signing (the prompt says "Unknown publisher" and SmartScreen warns on first run).
- `crates/gui/build.rs` embeds the icon (drawn by `icon_art.rs`, 16 to 256 px) and version details in
  `fastfind-gui.exe` with `winresource`, which needs `rc.exe` from the Windows SDK at build time. The setup
  uses the same drawing code.

## 19. Hard links

`FSCTL_ENUM_USN_DATA` reports one name per file, so until this change a file with several hard links was
listed under one path. On the dev machine that hid 62,671 names on C:, including most of
`C:\Windows\System32` (whose files are hard links into `WinSxS`).

**Finding the names.** After the enumeration, `scan_links` asks NTFS for every in-use file record with
`FSCTL_GET_NTFS_FILE_RECORD` (read-only, on the `GENERIC_READ` volume handle) on up to 8 threads, each
walking a range of record numbers downwards: the ioctl answers a request for a free record with the nearest
in-use record below it. `mft.rs` parses the record in safe, bounds-checked code: it checks the header,
applies the update-sequence fixups when they are still present, and walks the attributes for `$FILE_NAME`.
Short (8.3) aliases are not links and are skipped; the header's link count includes them (a captured record
with three links says 4), so the names are counted, not the header trusted. Names held in extension
records are credited to the base file. The builder drops the name it already has.

- Rejected: reading the MFT straight from the volume. It bypasses the file system's cache: 81 s for the
  1.4 GiB MFT of C: (about 17 MB/s on that SATA SSD), against about 3 s through the ioctl. The same slow
  uncached read explains the occasional 70–150 s scans noted in §17: they happen when the MFT is not cached.
- Rejected: running the link scan alongside the enumeration. Both slowed down (enumeration 2.5 s -> 7 s).

**Storing them.** Every additional name is an ordinary entry (own parent and name), so search, sorting and
paths need nothing new. `VolumeIndex.links` lists them as (record number, entry index), sorted, and is saved
as a new section: `FORMAT_VERSION` is now 2. The record map still points at one entry per record (the
"first name"). `validate` checks order, range, that each entry is listed once and that its record has a
first name.

**Keeping them current.** The delta keeps, per changed record, the list of its additional entries.
Journal records map to changes as follows:

| Journal record | Change | Effect |
|---|---|---|
| `FILE_DELETE` | Delete | every name of the file goes |
| lone `RENAME_OLD_NAME` | RenameFrom | remembers which name the next record replaces (multi-name files only) |
| `HARD_LINK_CHANGE` + `CLOSE` | Link / Unlink / LinkChange | see below |
| `HARD_LINK_CHANGE` without `CLOSE` | none | the close record repeats it |
| anything else | Upsert | the name it carries: updated if known, else replaces the renamed name, else (multi-name files) added |

A hard-link record does not say whether the link was added or removed. The live feed asks the volume
(`LinkProbe`: one `FSCTL_GET_NTFS_FILE_RECORD`, then "does this record hold that name?") and emits `Link`
or `Unlink`, both of which are safe to replay. If the answer is not in that one record (names continue in
extension records), it emits `LinkChange`, which the index resolves from its own state: a name it has is
removed, one it lacks is added. A file with a single name behaves exactly as before.

**Measured** (dev machine: i7-9700K, C: 1.47M entries on a SATA SSD, 2026-12-16, `fastfind index`,
3 runs each):

| | Before | After |
|---|---|---|
| Entries, 5 drives | 1,742,170 | 1,808,163 (Everything 1.4.1: 1,806,071) |
| Additional names on C: | 0 | 62,671 |
| Link scan of C: alone, 8 / 4 / 2 / 1 threads | - | 2.8–3.4 / 3.3 / 5.4 / 7.5 s |
| Full index, 5 drives, wall | 4.0 s | 8.7–10.3 s |
| Index on disk | 132 MB | 138 MB (1 MB of it the link table) |
| Live: link added / removed / renamed visible after | not tracked | 264 / 250 / 267 ms |

Result counts for `notepad.exe` (20), `setup log` (503), `ext:pdf` (823) and `windows\system32\ .dll`
(6,273) now equal Everything's. `report`, `*.config`, a regex and `e` differ by 3 to 4,601 (under 0.4%),
not investigated.

**Cost and open points.**
- A full index build takes about twice as long. Warm starts (loading the saved index) are unaffected.
  Deferring the link scan until after the first results are searchable would hide the cost; not done.
- A file whose names overflow into extension records and that the index does not hold all names of can
  keep a stale name after a link change (the `LinkChange` fallback guesses from index state).
- Walked (non-MFT) drives always listed every hard link and are unchanged.
- Alternate data streams are still not listed.

## 20. Languages

The window and the setup program are translated into 12 languages: English, Spanish, French, German,
Portuguese (Brazil), Chinese (Simplified), Chinese (Traditional), Japanese, Finnish, Swedish, Turkish and
Russian. The CLI, log lines and technical error details stay in English.

- **Which language.** `Lang` (in `crates/ntfs/src/locale.rs`, shared by both programs) maps the Windows
  display language id (`GetUserDefaultUILanguage`) to a translation: Chinese by region (Taiwan, Hong Kong,
  Macao: Traditional; otherwise Simplified), any Portuguese to the Brazilian one, anything untranslated to
  English. The window's gear menu overrides it ("Same as Windows" or one of the 12, each shown in its own
  name) and saves the choice as `lang=<code>` in `gui-settings.txt`; the change applies at once. A hidden
  `--lang <code>` forces a language for one run (used for the captures). The settings file is untrusted: only
  the 12 known codes are accepted. Setup follows the Windows language.
- **Texts.** `crates/gui/src/i18n.rs` holds one row per text with one column per language, so a missing
  translation does not compile. A test checks that no text is empty and that each has the same `{name}`
  placeholders as the English one. `crates/setup/src/strings.rs` does the same for setup's 8 messages.
- **Plurals.** Texts with a count avoid number-dependent grammar: the overview shows "Folders 406" rather
  than "406 folders", and Russian uses "Label: 5" forms.
- **Numbers.** Digit grouping and the decimal separator follow the language (`1,234.5`, `1.234,5`,
  `1 234,5`). Dates stay `YYYY-MM-DD HH:MM` and size units stay KB/MB/GB in every language.
- **Fonts.** Chinese and Japanese share code points with different shapes, so when the window is in one of
  them its own Windows font is loaded ahead of the general fallback: Microsoft YaHei (Simplified),
  Microsoft JhengHei (Traditional), Yu Gothic (Japanese).
- **Checked.** Every language was captured at 1280x760 with an empty search and with results. Eight were
  inspected (German, French, Russian, Turkish, Finnish, Japanese, both Chinese): all texts fit, nothing is cut
  off. English, Spanish, Portuguese and Swedish were captured but not inspected before a rerun overwrote them.
  The gear menu was opened in a test window and German, then Japanese, picked from it: every label and the
  number formats changed at once and `lang=ja` was saved. The menu scrolls when the window is short.
- **Cost, measured** (dev machine, release build, real 1.81M-entry index, `--bench-typing`, the build before
  the language work and this one run alternately, 5 runs each): no difference in English. First frame
  159–189 ms before, 144–178 ms after; keystroke to results p50 32 ms and p95 40–59 ms before, 39–43 ms
  after; UI code per frame p50 0.8–1.0 ms both; working set 380–389 MiB before, 381–383 MiB after.
  Chinese and Japanese use 12–22 MiB more (their font). Reading that font before the first frame cost about
  350 ms on a cold start (504 ms vs 138 ms), so it is now read on a background thread: first frame
  175–189 ms in Japanese and both Chinese (7 runs). One Japanese start took 12.9 s before that change; font
  reads measured 8–180 ms, so the cause is unknown and it did not recur in 10 later starts.
- **Not done.**
  - No fluent speaker has reviewed the translations (written by the model that built the app).
  - Right-to-left languages (Arabic, Urdu, Hebrew): the UI library cannot mirror the layout.
  - Drive error notes, query-parser errors and Windows error texts appear in English.
  - Setup does not read the window's language choice; it uses the Windows language.
  - Narrow windows were not captured per language; the status-bar key hints hide when space runs out.

## 21. MCP server

`fastfind-mcp.exe` (`crates/mcp`) lets an MCP client such as Claude Desktop or Claude Code search with
fastfind. The client starts it and speaks JSON-RPC 2.0 over stdin/stdout, one message per line
(MCP stdio transport; protocol versions 2024-11-05 to 2025-11-25, the client's choice when supported).
No MCP SDK: the protocol surface used (initialize, ping, tools/list, tools/call, notifications) is small
and hand-written in `server.rs`, which keeps the server free of an async runtime.

- **Tools.** Both are marked read-only (`readOnlyHint`).
  - `search_files`: `query` in fastfind syntax (described in the tool description), optional `mode`,
    `match_case`, `drives`, `sort`, `limit` (1–500, default 50) and `details` (size and date per result,
    read only when at most 200 results are returned). Returns a text listing plus `structuredContent`
    with the total count and the results.
  - `index_status`: drives, names per drive, scan method and the age of the saved index.
- **Index.** The server loads the saved indexes (same folders and trust rules as the CLI) on a background
  thread at start, and reloads them when an index file changes on disk. It never builds or updates an
  index itself: results are as fresh as the last save, and each search says so when the index is over an
  hour old. The fastfind window saves every 10 minutes while it runs as administrator, and on exit.
- **Untrusted input.** Messages over 1 MiB are refused unread; every argument is type- and range-checked;
  query length and nesting are bounded by the parser. Bad arguments come back as tool errors
  (`isError: true`) the model can correct, unknown methods and tools as JSON-RPC errors. Control characters
  in file names are replaced so one result stays on one line. The instructions tell the client that file
  names are data, not instructions (a file name could be written to look like one).
- **Read-only.** It opens no file except the index files and reads sizes and dates of returned rows; it
  starts no programs. Logs go to stderr only.
- **Measured** (dev machine, release build, real index of 1.81M names on 5 drives): a full session
  (handshake, tool list, status, three searches, one bad query) took 304 ms end to end, index load
  included; searches took 2.4–3.0 ms.
- **Not done.** No live updates (the server reads saved indexes only); no tool to open files (read-only by
  design); no HTTP transport.

## 22. Views

The result area has six layouts, named as in Explorer and picked from a View menu at the right of the tabs
row: Extra large icons, Large icons, Medium icons, Small icons, List and Details. The choice is saved in
`gui-settings.txt` (`view=xlarge|large|medium|small|list`; Details, the default, writes nothing).

- **Layout.** Details is the table (§ Phase 4). The others are tiles laid out by hand inside a
  `ScrollArea::show_viewport`: only tiles that intersect the viewport are built, so a 1.2M-row result
  costs the same per frame as a short one. Icon layouts put the name under the icon (two lines, wrapped
  anywhere) and stretch tiles to fill each row; Small icons puts the name beside a 16 px icon; List fills
  columns top to bottom and scrolls sideways (the mouse wheel scrolls it too). Arrow keys follow the
  layout; Left/Right go to the tiles only when the search box does not have focus.
- **Icons.** 16 px from `SHGetFileInfoW`; 48 px from the shell's `SHIL_EXTRALARGE` image list; 96 and
  256 px from `SHIL_JUMBO` (96 is the 256 px picture halved with alpha-weighted averaging). Icons without
  a 256 px picture come back from the jumbo list as their 48 px picture in a corner of a transparent
  256 px image; that case is detected and the 48 px icon is shown at its own size instead of stretched.
  Texture memory is bounded per size (4000 at 16 px, 2000 at 48, 500 at 96, 100 at 256: about 25 MiB
  for the 256 px cache at most).
- **Details table width.** egui_extras keeps column widths in its state; after the window grew the Path
  column kept its old width and the table did not fill the area. The table is now reset whenever the
  available width changes, which also drops widths dragged by hand.
- **Measured** (dev machine, release build, saved index of 1.81M names, `--bench-typing` script of 153
  steps, one run per layout): UI time per frame p50 0.36–0.69 ms, p99 1.4–6.1 ms; keystroke to results
  on screen p50 18.1–18.7 ms in every layout, the same as Details (17.9 ms).
