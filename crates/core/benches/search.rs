//! Criterion benchmarks on a synthetic 2M-entry index.
//! `cargo bench -p fastfind-core --bench search`

#![allow(clippy::expect_used, clippy::unwrap_used)] // benchmark code

use criterion::{criterion_group, criterion_main, Criterion};
use fastfind_core::{search, synth, Mode, Query, SearchOptions};

fn bench(c: &mut Criterion) {
    let ix = synth::generate(2_000_000, 0xFA57_F1D0).expect("generate");
    let _ = ix.dir_paths();
    let snap = fastfind_core::Snapshot::new(std::sync::Arc::new(ix));
    let vols = [&snap];
    let opts = SearchOptions {
        limit: Some(1000),
        ..Default::default()
    };
    let mut g = c.benchmark_group("search_2M");
    g.sample_size(30);
    for (name, q, mode) in [
        ("substring_selective", "invoice", Mode::Substring),
        ("substring_common", "dll", Mode::Substring),
        ("substring_1char", "e", Mode::Substring),
        ("and_or_not", "budget | invoice !draft", Mode::Substring),
        ("ext", "ext:pdf", Mode::Substring),
        ("glob", "*.rs", Mode::Substring),
        ("whole_word", "ww:core", Mode::Substring),
        ("path", "path:windows ext:dll", Mode::Substring),
        ("regex", r"^config.*\.json$", Mode::Regex),
        ("fuzzy", "mcrsftwndws", Mode::Fuzzy),
    ] {
        let query = Query::parse(q, mode, false).expect("parse");
        g.bench_function(name, |b| b.iter(|| search(&vols, &query, &opts).total));
    }
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
