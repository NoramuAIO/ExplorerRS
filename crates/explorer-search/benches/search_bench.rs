//! Criterion benchmarks for `explorer-search`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use criterion::{Criterion, criterion_group, criterion_main};
use crossbeam_channel::unbounded;
use explorer_fs::ExtInterner;
use explorer_search::{HotMemoryIndexBackend, SearchBackend, parse_query};

fn bench_hot_index_100k_search(c: &mut Criterion) {
    let interner = Arc::new(ExtInterner::new());
    let index = HotMemoryIndexBackend::new(interner, 64 * 1024 * 1024);
    let root = Path::new("C:\\synthetic_bench_root");
    let inserted = index.insert_synthetic_records(root, 100_000);
    assert_eq!(inserted, 100_000);

    let query = parse_query("repfin_999 ext:rs", 0);
    let cancel = AtomicBool::new(false);

    c.bench_function("hot_index_100k_fuzzy_ext_search", |b| {
        b.iter(|| {
            let (tx, rx) = unbounded();
            let Ok(stats) = index.search(&query, root, &cancel, &tx) else {
                panic!("benchmark search failed");
            };
            drop(tx);
            let _count = rx.iter().count();
            stats
        });
    });
}

criterion_group!(benches, bench_hot_index_100k_search);
criterion_main!(benches);
