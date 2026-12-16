//! `fastfind` command-line interface.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::sync::Arc;

use fastfind_core::{
    persist, search, ChangeBatch, LivePolicy, LiveVolume, Mode, Query, SearchOptions, Snapshot,
    Sort, Updater, VolumeIndex,
};
use fastfind_ntfs::UsnFeed;
use serde::Serialize;

#[derive(Parser)]
#[command(name = "fastfind", version, about = "Find files by name, instantly")]
struct Cli {
    /// Debug logging (RUST_LOG overrides).
    #[arg(short, long, global = true)]
    verbose: bool,
    /// No summary lines on stderr.
    #[arg(short, long, global = true)]
    quiet: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Build the index of every fixed drive: NTFS from the MFT when elevated,
    /// otherwise (or for other file systems) by walking the folders.
    Index {
        /// Drive letter(s) to index. Default: all fixed drives.
        #[arg(short, long = "drive", value_parser = parse_drive)]
        drives: Vec<char>,
        /// Do not save the index to disk.
        #[arg(long)]
        no_save: bool,
    },
    /// Search the saved index.
    ///
    /// Syntax: space = AND, `|` = OR, `!` = NOT, `( )` groups, "quotes" for
    /// phrases. Modifiers: ext:rs;toml  path:text  folder:[text]  file:[text]
    /// drive:c  ww:word  case:Text  regex:"pattern". A term with `\` matches the
    /// full path; a term with `*` or `?` is a glob over the whole name.
    Search(SearchArgs),
    /// Keep the index current until Ctrl+C, saving on exit: MFT-indexed
    /// drives from the USN journal (needs Administrator), walked drives by
    /// rescanning after changes. With --query, re-runs the query on every
    /// change and prints what entered or left the results.
    Watch {
        /// Drive letter(s). Default: all indexed drives.
        #[arg(short, long = "drive", value_parser = parse_drive)]
        drives: Vec<char>,
        /// Query to re-run on every change.
        #[arg(long)]
        query: Option<String>,
    },
    /// Show index statistics and memory use.
    Stats {
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("mode").args(["regex", "glob", "fuzzy", "word"])))]
struct SearchArgs {
    query: String,
    /// Treat the whole query as one regular expression over the name.
    #[arg(long)]
    regex: bool,
    /// Treat every word as a glob over the whole name.
    #[arg(long)]
    glob: bool,
    /// Fuzzy match over the name, ranked by score.
    #[arg(long)]
    fuzzy: bool,
    /// Match whole words only.
    #[arg(long)]
    word: bool,
    /// Case-sensitive matching.
    #[arg(long)]
    case: bool,
    /// Sort order (fuzzy results are ranked by score).
    #[arg(long, value_enum, default_value_t = SortArg::Name)]
    sort: SortArg,
    /// Maximum results to print.
    #[arg(short, long, default_value_t = 100)]
    limit: usize,
    /// One JSON object per line.
    #[arg(long)]
    json: bool,
    /// Only search these drive(s).
    #[arg(short, long = "drive", value_parser = parse_drive)]
    drives: Vec<char>,
    /// Do not apply journal changes since the index was saved.
    #[arg(long)]
    no_update: bool,
    /// Re-run the search N more times and print latency percentiles.
    #[arg(long, default_value_t = 0, hide = true)]
    repeat: usize,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum SortArg {
    Name,
    Path,
}

fn parse_drive(s: &str) -> Result<char, String> {
    let c = s.trim_end_matches(['\\', ':']).chars().collect::<Vec<_>>();
    match c.as_slice() {
        [c] if c.is_ascii_alphabetic() => Ok(c.to_ascii_uppercase()),
        _ => Err(format!("not a drive letter: {s}")),
    }
}

fn main() {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    if let Err(e) = run(cli) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn init_logging(verbose: bool) {
    use tracing_subscriber::EnvFilter;
    let default = if verbose { "debug" } else { "warn" };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
}

fn run(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Index { drives, no_save } => cmd_index(drives, no_save, cli.quiet),
        Cmd::Search(a) => cmd_search(&a, cli.quiet),
        Cmd::Watch { drives, query } => cmd_watch(&drives, query.as_deref(), cli.quiet),
        Cmd::Stats { json } => cmd_stats(json),
    }
}

fn index_dir() -> Result<PathBuf> {
    Ok(fastfind_ntfs::index_dir()?)
}

fn index_file(dir: &Path, ix: &VolumeIndex) -> PathBuf {
    dir.join(persist::index_file_name(ix.meta()))
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `s` with control characters replaced, so a hostile file name cannot send
/// escape sequences to the terminal. JSON output escapes them itself.
fn printable(s: &str) -> std::borrow::Cow<'_, str> {
    if s.chars().any(char::is_control) {
        s.chars()
            .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
            .collect::<String>()
            .into()
    } else {
        s.into()
    }
}

fn mib(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

// ---------------------------------------------------------------- index

fn cmd_index(mut drives: Vec<char>, no_save: bool, quiet: bool) -> Result<()> {
    let elevated = fastfind_ntfs::is_elevated();
    if drives.is_empty() {
        drives = fastfind_ntfs::fixed_drives()
            .into_iter()
            .map(|d| d.letter)
            .collect();
    }
    if drives.is_empty() {
        bail!("no fixed drives found");
    }
    if !elevated && !quiet {
        eprintln!(
            "not elevated: walking folders (slower, only what you can list). Run from an elevated \
             terminal to read NTFS drives from the MFT."
        );
    }
    let dir = index_dir()?;
    if !no_save {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let total = Instant::now();

    // One thread per volume: enumeration is I/O-bound per device.
    let results: Vec<(char, Result<String>)> = std::thread::scope(|s| {
        let handles: Vec<_> = drives
            .iter()
            .map(|&d| {
                let dir = &dir;
                (d, s.spawn(move || index_one(d, dir, no_save, elevated)))
            })
            .collect();
        handles
            .into_iter()
            .map(|(d, h)| {
                (
                    d,
                    h.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("indexing thread panicked"))),
                )
            })
            .collect()
    });

    let mut failed = 0;
    for (d, r) in &results {
        match r {
            Ok(line) => println!("{line}"),
            Err(e) => {
                failed += 1;
                println!("{d}:  FAILED: {e:#}");
            }
        }
    }
    if !quiet {
        let mem = fastfind_ntfs::process_memory();
        eprintln!(
            "total {:.2} s wall, peak working set {:.0} MiB",
            total.elapsed().as_secs_f64(),
            mib(mem.peak_working_set)
        );
    }
    if failed == results.len() {
        bail!("no volume was indexed");
    }
    Ok(())
}

fn index_one(drive: char, dir: &Path, no_save: bool, elevated: bool) -> Result<String> {
    let (ix, outcome) = fastfind_ntfs::index_drive(drive, elevated)?;
    let mut save_ms = 0.0;
    let mut saved = String::new();
    if !no_save {
        let t = Instant::now();
        let path = index_file(dir, &ix);
        persist::save(&ix, &path).with_context(|| format!("saving {}", path.display()))?;
        save_ms = ms(t.elapsed());
        let size = std::fs::metadata(&path)
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        saved = format!(", saved {:.0} MiB in {:.0} ms", mib(size), save_ms);
    }
    let mem = ix.memory();
    tracing::debug!(?outcome, ?mem, save_ms, "indexed");
    let n = ix.len() - 1;
    let report = match outcome {
        fastfind_ntfs::IndexOutcome::Mft(r) => r,
        fastfind_ntfs::IndexOutcome::Walk { report: w, why } => {
            return Ok(format!(
                "{}:  {} walk ({why})  {} entries ({} dirs, {} folders unreadable, {} links not followed) in {:.2} s; \
                 index {:.0} MiB = {:.1} B/entry{}",
                drive,
                ix.meta().fs_name,
                thousands(n),
                thousands(w.dirs),
                thousands(w.unreadable_dirs),
                thousands(w.links_not_followed),
                w.elapsed.as_secs_f64(),
                mib(mem.total()),
                mem.total() as f64 / n.max(1) as f64,
                saved
            ));
        }
    };
    Ok(format!(
        "{}:  NTFS/MFT  {} entries ({} dirs, {} orphans, {}) in {:.2} s (enum {:.2} s, ioctl {:.2} s, {} ioctls, {:.0} MiB; build {:.2} s); \
         index {:.0} MiB = {:.1} B/entry{}",
        drive,
        thousands(n),
        thousands(ix.dir_count()),
        thousands(report.build.orphans),
        match &report.links {
            Ok(l) => format!(
                "{} extra hard-link names in {:.2} s",
                thousands(report.build.links),
                l.time.as_secs_f64()
            ),
            Err(why) => format!("hard-link scan failed: {why}"),
        },
        (report.enum_time
            + report.build_time
            + report.links.as_ref().map_or(std::time::Duration::ZERO, |l| l.time))
        .as_secs_f64(),
        report.enum_time.as_secs_f64(),
        report.ioctl_time.as_secs_f64(),
        report.ioctl_calls,
        mib(report.bytes_read),
        report.build_time.as_secs_f64(),
        mib(mem.total()),
        mem.total() as f64 / n.max(1) as f64,
        saved
    ))
}

// ---------------------------------------------------------------- load

fn load_all(drives: &[char]) -> Result<(Vec<VolumeIndex>, Duration)> {
    let dirs = fastfind_ntfs::index_load_dirs()?;
    let t = Instant::now();
    let (out, bad) = persist::load_dirs(&dirs, drives);
    for (p, e) in bad {
        tracing::warn!(file = %p.display(), error = %e, "ignoring unreadable index; re-run `fastfind index`")
    }
    if out.is_empty() {
        bail!(
            "no index found in {}: run `fastfind index` first",
            dirs.iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(" or ")
        );
    }
    Ok((out, t.elapsed()))
}

// ---------------------------------------------------------------- warm start

/// Compact and save after a catch-up once the delta reaches this size
/// (the live policy's compaction threshold)...
const SAVE_AFTER_CHANGES: usize = 50_000;
/// ...or once the catch-up took this long, so the next search does not
/// repeat it.
const SAVE_AFTER_CATCH_UP: Duration = Duration::from_millis(100);

/// One loaded volume, caught up from its journal when possible.
struct Warm {
    snap: Arc<Snapshot>,
    updater: Option<Updater<UsnFeed>>,
    /// Human-readable catch-up outcome.
    note: String,
    applied: usize,
    rescanned: bool,
    /// Time the catch-up took.
    took: Duration,
}

/// Loads the saved indexes and, if `update` and elevated, applies journal
/// changes since they were saved. Returns the volumes, load time and total
/// warm-start time (load + catch-up).
fn warm_start(drives: &[char], update: bool) -> Result<(Vec<Warm>, Duration, Duration)> {
    let t = Instant::now();
    let (indexes, load_time) = load_all(drives)?;
    let elevated = fastfind_ntfs::is_elevated();
    let warm: Vec<Warm> = std::thread::scope(|s| {
        let hs: Vec<_> = indexes
            .into_iter()
            .map(|ix| s.spawn(move || catch_up(ix, update, elevated)))
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    Ok((warm, load_time, t.elapsed()))
}

fn catch_up(ix: VolumeIndex, update: bool, elevated: bool) -> Warm {
    let drive = ix.meta().drive;
    // An empty reason means "nothing to report" (the caller summarises).
    let stale = |ix: VolumeIndex, why: String| Warm {
        snap: Arc::new(Snapshot::from(ix)),
        updater: None,
        note: if why.is_empty() {
            why
        } else {
            format!("{drive}: {why}")
        },
        applied: 0,
        rescanned: false,
        took: Duration::ZERO,
    };
    if !update {
        return stale(ix, String::new());
    }
    // Walked volumes have no journal: they update under `watch` or the GUI.
    if !elevated || ix.meta().method == fastfind_core::ScanMethod::Walk {
        return stale(ix, String::new());
    }
    let feed = match UsnFeed::open(ix.meta()) {
        Ok(f) => f,
        Err(e) => return stale(ix, format!("journal not applied: {e}")),
    };
    let mut up = Updater::new(ix, feed);
    let t = Instant::now();
    let mut batch = ChangeBatch::new();
    match up.update(&mut batch) {
        Ok(st) => {
            let note = format!(
                "{drive}: caught up {} journal records ({} changes) in {:.0} ms{}",
                thousands(st.records),
                thousands(st.applied),
                ms(t.elapsed()),
                if st.rescanned {
                    " after a full rescan (journal reset)"
                } else {
                    ""
                }
            );
            tracing::debug!(?st, "catch-up");
            Warm {
                snap: Arc::new(up.snapshot()),
                note,
                applied: st.applied,
                rescanned: st.rescanned,
                took: t.elapsed(),
                updater: Some(up),
            }
        }
        Err(e) => Warm {
            snap: Arc::new(up.snapshot()),
            note: format!("{drive}: journal catch-up failed: {e}"),
            applied: 0,
            rescanned: false,
            took: Duration::ZERO,
            updater: None,
        },
    }
}

/// Saves volumes whose catch-up was slow, left a large delta, or rescanned.
fn save_if_large(warm: &mut [Warm]) -> Result<()> {
    let dir = index_dir()?;
    for w in warm.iter_mut() {
        let Some(up) = w.updater.as_mut() else {
            continue;
        };
        let slow = w.applied > 0 && w.took >= SAVE_AFTER_CATCH_UP;
        if up.delta().size() >= SAVE_AFTER_CHANGES || w.rescanned || slow {
            let path = index_file(&dir, up.base());
            let t = Instant::now();
            up.save(&path)
                .with_context(|| format!("saving {}", path.display()))?;
            tracing::debug!(file = %path.display(), ms = ms(t.elapsed()), "saved after catch-up");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- watch

fn cmd_watch(drives: &[char], query: Option<&str>, quiet: bool) -> Result<()> {
    let elevated = fastfind_ntfs::is_elevated();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let stop = Arc::clone(&stop);
        ctrlc::set_handler(move || stop.store(true, std::sync::atomic::Ordering::Relaxed))
            .context("installing the Ctrl+C handler")?;
    }
    let (warm, load_time, total) = warm_start(drives, true)?;
    let dir = index_dir()?;
    let mut live: Vec<LiveVolume> = Vec::new();
    let mut watchers = Vec::new();
    let on_publish = |s: &Arc<Snapshot>| {
        tracing::debug!(drive = %s.meta().drive, generation = s.generation(), delta = s.delta().size(), "published");
    };
    for w in warm {
        if !w.note.is_empty() {
            eprintln!("{}", w.note);
        }
        let base = Arc::clone(w.snap.base());
        let policy = LivePolicy {
            save_path: Some(index_file(&dir, &base)),
            ..LivePolicy::default()
        };
        let drive = base.meta().drive;
        if let Some(up) = w.updater {
            live.push(LiveVolume::start(up, policy, on_publish));
        } else if base.meta().method == fastfind_core::ScanMethod::Walk {
            let (feed, watcher) = fastfind_ntfs::walk_feed(drive, Duration::ZERO);
            watchers.extend(watcher);
            live.push(LiveVolume::start(
                Updater::from_shared(base, feed),
                policy,
                on_publish,
            ));
            if !quiet {
                eprintln!("{drive}: walked index; rescanned after changes (no change journal)");
            }
        } else if !elevated {
            eprintln!("{drive}: MFT index needs an elevated terminal to stay current; not watched");
        }
    }
    if live.is_empty() {
        bail!("no volume could be watched");
    }
    if !quiet {
        eprintln!(
            "ready in {:.0} ms (index load {:.0} ms); watching {} volume(s), Ctrl+C to stop",
            ms(total),
            ms(load_time),
            live.len()
        );
    }

    let parsed = match query {
        Some(q) => Some(Query::parse(q, Mode::Substring, false)?),
        None => None,
    };
    let run_query = |snaps: &[Arc<Snapshot>]| -> std::collections::BTreeSet<String> {
        let Some(q) = &parsed else {
            return Default::default();
        };
        let vols: Vec<&Snapshot> = snaps.iter().map(|s| &**s).collect();
        let r = search(&vols, q, &SearchOptions::default());
        r.hits.iter().map(|h| vols[h.volume].path(h.idx)).collect()
    };
    let mut gens: Vec<u64> = live.iter().map(|l| l.snapshot().generation()).collect();
    let mut shown = run_query(&live.iter().map(|l| l.snapshot()).collect::<Vec<_>>());
    if let Some(q) = query {
        println!("{q:?}: {} matches", thousands(shown.len()));
    }
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
        let snaps: Vec<Arc<Snapshot>> = live.iter().map(|l| l.snapshot()).collect();
        let now: Vec<u64> = snaps.iter().map(|s| s.generation()).collect();
        if now == gens {
            continue;
        }
        for (s, (old, new)) in snaps.iter().zip(gens.iter().zip(&now)) {
            if old != new && !quiet {
                eprintln!(
                    "{}: generation {new}, {} entries, delta {}",
                    s.meta().drive,
                    thousands(s.live_len()),
                    thousands(s.delta().size())
                );
            }
        }
        gens = now;
        if parsed.is_some() {
            let t = Instant::now();
            let fresh = run_query(&snaps);
            for p in fresh.difference(&shown) {
                println!("+ {}", printable(p));
            }
            for p in shown.difference(&fresh) {
                println!("- {}", printable(p));
            }
            if !quiet {
                eprintln!(
                    "  {} matches (query {:.1} ms)",
                    thousands(fresh.len()),
                    ms(t.elapsed())
                );
            }
            shown = fresh;
        }
    }
    drop(watchers);
    eprintln!("stopping: saving indexes…");
    for l in live {
        let st = l.status();
        let drive = l.snapshot().meta().drive;
        match l.stop() {
            Ok(()) => eprintln!(
                "{drive}: {} records, {} changes, {} compactions, {} periodic saves; saved",
                thousands(st.records as usize),
                thousands(st.applied as usize),
                st.compactions,
                st.saves
            ),
            Err(e) => eprintln!("{drive}: stopped with error: {e}"),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- search

#[derive(Serialize)]
struct JsonHit<'a> {
    path: &'a str,
    name: &'a str,
    is_dir: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    score: Option<u32>,
}

fn cmd_search(a: &SearchArgs, quiet: bool) -> Result<()> {
    let mode = if a.regex {
        Mode::Regex
    } else if a.glob {
        Mode::Glob
    } else if a.fuzzy {
        Mode::Fuzzy
    } else if a.word {
        Mode::WholeWord
    } else {
        Mode::Substring
    };
    let sort = match a.sort {
        SortArg::Name => Sort::Name,
        SortArg::Path => Sort::Path,
    };
    let (mut warm, load_time, ready) = warm_start(&a.drives, !a.no_update)?;
    let vols: Vec<&Snapshot> = warm.iter().map(|w| &*w.snap).collect();
    let opts = SearchOptions {
        sort,
        limit: Some(a.limit),
        cancel: None,
    };

    let t = Instant::now();
    let query = Query::parse(&a.query, mode, a.case)?;
    let result = search(&vols, &query, &opts);
    let first = t.elapsed();

    let stdout = std::io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut path = String::new();
    for h in &result.hits {
        let snap = vols[h.volume];
        path.clear();
        snap.path_into(h.idx, &mut path);
        if a.json {
            let name = fastfind_core::text::display(snap.name(h.idx));
            let hit = JsonHit {
                path: &path,
                name: &name,
                is_dir: snap.is_dir(h.idx),
                score: (mode == Mode::Fuzzy).then_some(h.score),
            };
            serde_json::to_writer(&mut out, &hit)?;
            out.write_all(b"\n")?;
        } else {
            writeln!(out, "{}", printable(&path))?;
        }
    }
    out.flush()?;
    if !quiet {
        if !a.no_update && !fastfind_ntfs::is_elevated() {
            eprintln!("results may be stale: applying changes made since the index was saved needs an elevated terminal");
        }
        for w in &warm {
            if !w.note.is_empty() && (w.applied > 0 || w.updater.is_none()) {
                eprintln!("{}", w.note);
            }
        }
        let entries: usize = vols.iter().map(|s| s.live_len()).sum();
        eprintln!(
            "{} matches (showing {}) in {:.1} ms over {} entries; ready in {:.0} ms (index load {:.0} ms)",
            thousands(result.total),
            result.hits.len(),
            ms(first),
            thousands(entries),
            ms(ready),
            ms(load_time)
        );
    }
    if a.repeat > 0 {
        let mut times: Vec<Duration> = (0..a.repeat)
            .map(|_| {
                let t = Instant::now();
                if let Ok(q) = Query::parse(&a.query, mode, a.case) {
                    std::hint::black_box(search(&vols, &q, &opts).total);
                }
                t.elapsed()
            })
            .collect();
        times.sort();
        let p = |q: f64| ms(times[((times.len() - 1) as f64 * q).round() as usize]);
        eprintln!(
            "repeat {}: p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, max {:.2} ms",
            a.repeat,
            p(0.50),
            p(0.95),
            p(0.99),
            p(1.0)
        );
    }
    drop(vols);
    save_if_large(&mut warm)
}

// ---------------------------------------------------------------- stats

#[derive(Serialize)]
struct VolumeStats {
    drive: char,
    fs: String,
    method: String,
    entries: usize,
    dirs: usize,
    files: usize,
    avg_name_bytes: f64,
    index_bytes: usize,
    bytes_per_entry: f64,
    memory: fastfind_core::MemoryBreakdown,
    journal_id: Option<u64>,
    next_usn: Option<i64>,
    indexed_at_unix: u64,
}

fn cmd_stats(json: bool) -> Result<()> {
    let elevated = fastfind_ntfs::is_elevated();
    let (indexes, load_time) = load_all(&[])?;
    let stats: Vec<VolumeStats> = indexes
        .iter()
        .map(|ix| {
            let n = ix.len() - 1;
            let dirs = ix.dir_count();
            let mem = ix.memory();
            VolumeStats {
                drive: ix.meta().drive,
                fs: ix.meta().fs_name.clone(),
                method: fastfind_ntfs::method_label(ix.meta(), elevated),
                entries: n,
                dirs,
                files: n - dirs,
                avg_name_bytes: ix.name_bytes() as f64 / n.max(1) as f64,
                index_bytes: mem.total(),
                bytes_per_entry: mem.total() as f64 / n.max(1) as f64,
                memory: mem,
                journal_id: ix.meta().journal_id,
                next_usn: ix.meta().next_usn,
                indexed_at_unix: ix.meta().indexed_at_unix,
            }
        })
        .collect();
    let proc_mem = fastfind_ntfs::process_memory();
    if json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }
    for s in &stats {
        println!(
            "{}:  {} via {}  {} entries ({} dirs, {} files)  avg name {:.1} B  index {:.0} MiB ({:.1} B/entry)  {}",
            s.drive,
            s.fs,
            s.method,
            thousands(s.entries),
            thousands(s.dirs),
            thousands(s.files),
            s.avg_name_bytes,
            mib(s.index_bytes),
            s.bytes_per_entry,
            match (s.journal_id, s.next_usn) {
                (Some(j), Some(u)) if s.method == "MFT" => format!("journal {j:#x} @ USN {u}"),
                _ => "no journal".to_string(),
            },
        );
        let m = &s.memory;
        println!(
            "     entries {:.0} MiB, names {:.0} MiB, folded {:.0} MiB, seq {:.0} MiB, id map {:.0} MiB, name rank {:.0} MiB",
            mib(m.entries),
            mib(m.names),
            mib(m.folded),
            mib(m.seq),
            mib(m.rec_to_idx),
            mib(m.name_rank)
        );
    }
    for d in fastfind_ntfs::fixed_drives() {
        if !stats.iter().any(|s| s.drive == d.letter) {
            println!(
                "{}:  {}  not indexed: run `fastfind index --drive {}`",
                d.letter, d.fs_name, d.letter
            );
        }
    }
    let total_entries: usize = stats.iter().map(|s| s.entries).sum();
    let total_bytes: usize = stats.iter().map(|s| s.index_bytes).sum();
    println!(
        "total: {} entries, {:.0} MiB index ({:.1} B/entry); process working set {:.0} MiB, private {:.0} MiB; load {:.0} ms",
        thousands(total_entries),
        mib(total_bytes),
        total_bytes as f64 / total_entries.max(1) as f64,
        mib(proc_mem.working_set),
        mib(proc_mem.private_bytes),
        ms(load_time)
    );
    Ok(())
}
