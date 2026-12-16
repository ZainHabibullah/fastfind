//! Latency percentiles (p50/p95/p99/max) per query on a synthetic index.
//! Criterion reports means and confidence intervals, not tail latency, so
//! this harness complements `benches/search.rs`.
//!
//! `cargo bench -p fastfind-core --bench latency`  (FF_ENTRIES, FF_ITERS override)
//!
//! The last section measures live updates: applying a batch of changes,
//! publishing a snapshot, querying with the delta and compacting it.

#![allow(clippy::expect_used, clippy::unwrap_used)] // benchmark code

use std::time::{Duration, Instant};

use std::sync::Arc;

use fastfind_core::compact::compact;
use fastfind_core::index::RECORD_MASK;
use fastfind_core::{
    flags, search, synth, ChangeBatch, Delta, Mode, Query, SearchOptions, Snapshot, Sort,
    VolumeIndex,
};

pub const QUERIES: &[(&str, &str, Mode)] = &[
    ("substring, selective", "invoice", Mode::Substring),
    ("substring, common ext", "dll", Mode::Substring),
    ("substring, 1 char", "e", Mode::Substring),
    ("empty query (all)", "", Mode::Substring),
    ("typing: r", "r", Mode::Substring),
    ("typing: re", "re", Mode::Substring),
    ("typing: rep", "rep", Mode::Substring),
    ("typing: repo", "repo", Mode::Substring),
    ("typing: report", "report", Mode::Substring),
    ("AND", "report final", Mode::Substring),
    ("OR + NOT", "budget | invoice !draft", Mode::Substring),
    ("ext:", "ext:pdf", Mode::Substring),
    ("glob *.rs", "*.rs", Mode::Substring),
    ("glob micro*win*", "micro*win*", Mode::Substring),
    ("whole word", "ww:core", Mode::Substring),
    ("folder:", "folder:cache", Mode::Substring),
    ("path: + ext:", "path:windows ext:dll", Mode::Substring),
    ("path with \\", "windows\\system", Mode::Substring),
    ("regex (no literal)", r"^config.*\.json$", Mode::Regex),
    ("fuzzy", "mcrsftwndws", Mode::Fuzzy),
];

fn pct(sorted: &[Duration], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i].as_secs_f64() * 1000.0
}

fn main() {
    let entries: usize = std::env::var("FF_ENTRIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000_000);
    let iters: usize = std::env::var("FF_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let t = Instant::now();
    let ix = synth::generate(entries, 0xFA57_F1D0).expect("generate");
    let gen = t.elapsed();
    let mem = ix.memory();
    println!(
        "synthetic index: {} entries ({} dirs), avg name {:.1} B, {:.0} MiB ({:.1} B/entry), generated+built in {:.2} s",
        ix.len() - 1,
        ix.dir_count(),
        ix.name_bytes() as f64 / (ix.len() - 1) as f64,
        mem.total() as f64 / 1048576.0,
        mem.total() as f64 / (ix.len() - 1) as f64,
        gen.as_secs_f64()
    );
    println!(
        "threads: {}, iterations per query: {iters}, limit 1000, sort by name",
        rayon::current_num_threads()
    );
    let t = Instant::now();
    let dp = ix.dir_paths();
    println!(
        "folder-path table (first path query / path sort): built in {:.0} ms, {:.0} MiB\n",
        t.elapsed().as_secs_f64() * 1000.0,
        dp.heap_bytes() as f64 / 1048576.0
    );

    println!(
        "{:<24} {:>10} {:>9} {:>9} {:>9} {:>9}",
        "query", "matches", "p50 ms", "p95 ms", "p99 ms", "max ms"
    );
    let snap = fastfind_core::Snapshot::new(std::sync::Arc::new(ix));
    let vols = [&snap];
    let opts = SearchOptions {
        limit: Some(1000),
        ..Default::default()
    };
    for (label, q, mode) in QUERIES {
        let query = Query::parse(q, *mode, false).expect("parse");
        let mut total = 0;
        for _ in 0..3 {
            total = search(&vols, &query, &opts).total;
        }
        let mut times: Vec<Duration> = (0..iters)
            .map(|_| {
                let t = Instant::now();
                // Parsing is part of what a keystroke costs.
                let query = Query::parse(q, *mode, false).expect("parse");
                let r = search(&vols, &query, &opts);
                std::hint::black_box(r.hits.len());
                t.elapsed()
            })
            .collect();
        times.sort();
        println!(
            "{:<24} {:>10} {:>9.2} {:>9.2} {:>9.2} {:>9.2}",
            label,
            total,
            pct(&times, 0.50),
            pct(&times, 0.95),
            pct(&times, 0.99),
            pct(&times, 1.0)
        );
    }
    let query = Query::parse("e", Mode::Substring, false).expect("parse");
    for (label, sort) in [
        ("'e' unlimited, name sort", Sort::Name),
        ("'e' unlimited, path sort", Sort::Path),
    ] {
        let opts = SearchOptions {
            sort,
            ..Default::default()
        };
        let mut times: Vec<Duration> = (0..10.min(iters))
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(search(&vols, &query, &opts).hits.len());
                t.elapsed()
            })
            .collect();
        times.sort();
        println!(
            "{:<24} {:>10} {:>9.2} {:>9} {:>9} {:>9.2}",
            label,
            "all",
            pct(&times, 0.5),
            "",
            "",
            pct(&times, 1.0)
        );
    }
    live_section(snap.base(), iters);
}

/// Times one closure `iters` times; returns (first, p50) in ms.
fn time_it(iters: usize, mut f: impl FnMut()) -> (f64, f64) {
    let mut times: Vec<Duration> = (0..iters.max(1))
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .collect();
    let first = times[0].as_secs_f64() * 1000.0;
    times.sort();
    (first, pct(&times, 0.5))
}

fn live_section(base: &Arc<VolumeIndex>, iters: usize) {
    println!(
        "\nlive updates (batch of N changes: 40% renames, 30% creates, 29% deletes, 1% folder renames):"
    );
    println!(
        "{:>8} {:>9} {:>11} {:>13} {:>11} {:>13} {:>11} {:>13} {:>11}",
        "changes",
        "apply ms",
        "publish ms",
        "'report' 1st",
        "p50",
        "path: 1st",
        "p50",
        "path sort 1st",
        "compact ms"
    );
    let mut id_of = vec![0u64; base.len()];
    for (id, idx) in base.file_ids() {
        id_of[idx as usize] = id;
    }
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    for i in 1..base.len() as u32 {
        if base.entry(i).is_dir() {
            dirs.push(i);
        } else {
            files.push(i);
        }
    }
    let max_rec = id_of.iter().map(|id| id & RECORD_MASK).max().unwrap_or(0);
    let mut rng = 0x2545_F491_4F6C_DD1Du64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    for n in [1_000usize, 10_000, 50_000] {
        let mut batch = ChangeBatch::new();
        let mut new_rec = max_rec + 1;
        for k in 0..n {
            let pick = |v: &Vec<u32>, r: u64| v[(r % v.len() as u64) as usize];
            match next() % 100 {
                0..=39 => {
                    let f = pick(&files, next());
                    let p = base.entry(f).parent;
                    let name = format!("renamed_{k}.txt");
                    batch.push_upsert(id_of[f as usize], id_of[p as usize], name.encode_utf16(), 0);
                }
                40..=69 => {
                    let d = pick(&dirs, next());
                    let name = format!("new_report_{k}.pdf");
                    batch.push_upsert(
                        new_rec | (1 << 48),
                        id_of[d as usize],
                        name.encode_utf16(),
                        0,
                    );
                    new_rec += 1;
                }
                70..=98 => batch.push_delete(id_of[pick(&files, next()) as usize]),
                _ => {
                    let d = pick(&dirs, next());
                    let p = base.entry(d).parent;
                    let name = format!("renamed_dir_{k}");
                    batch.push_upsert(
                        id_of[d as usize],
                        id_of[p as usize],
                        name.encode_utf16(),
                        flags::DIR,
                    );
                }
            }
        }
        let mut delta = Delta::new(base);
        let t = Instant::now();
        delta.apply(base, &batch).expect("apply");
        let apply = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let view = Snapshot::with_delta(Arc::clone(base), Arc::new(delta.clone()), 1, None);
        let publish = t.elapsed().as_secs_f64() * 1000.0;
        let vols = [&view];
        let run = |q: &str, sort: Sort| {
            let q = Query::parse(q, Mode::Substring, false).expect("parse");
            let opts = SearchOptions {
                sort,
                limit: Some(1000),
                ..Default::default()
            };
            std::hint::black_box(search(&vols, &q, &opts).total);
        };
        let (q1, qp50) = time_it(iters, || run("report", Sort::Name));
        let (p1, pp50) = time_it(iters, || run("path:windows ext:dll", Sort::Name));
        let (s1, _) = time_it(1, || run("report", Sort::Path));
        let t = Instant::now();
        let c = compact(&view).expect("compact");
        let compact_ms = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(c.len() - 1, view.live_len());
        println!(
            "{:>8} {:>9.2} {:>11.2} {:>13.2} {:>11.2} {:>13.2} {:>11.2} {:>13.2} {:>11.0}",
            n, apply, publish, q1, qp50, p1, pp50, s1, compact_ms
        );
    }
}
