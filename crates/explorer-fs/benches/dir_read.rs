//! Criterion benchmarks for streaming Win32 directory reads (`1,000` full read and `50,000`
//! time-to-first-chunk latency).

use std::fs::File;
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use criterion::{Criterion, criterion_group, criterion_main};
use crossbeam_channel::{bounded, unbounded};
use explorer_fs::{DirChunk, ExtInterner, ReadOptions, stream_directory};
use tempfile::TempDir;

const EXTENSIONS: [&str; 6] = ["txt", "pdf", "png", "rs", "json", "log"];

fn create_populated_dir(file_count: usize) -> TempDir {
    let dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(err) => panic!("failed to create benchmark tempdir: {err}"),
    };

    let worker_count = 4_usize.min(file_count.max(1));
    let chunk = file_count.div_ceil(worker_count);
    let root = dir.path();

    thread::scope(|scope| {
        for worker in 0..worker_count {
            let start = worker * chunk;
            let end = (start + chunk).min(file_count);
            if start >= end {
                continue;
            }
            scope.spawn(move || {
                for idx in start..end {
                    let ext = EXTENSIONS[idx % EXTENSIONS.len()];
                    let path = root.join(format!("entry_{idx:05}.{ext}"));
                    if let Err(err) = File::create(&path) {
                        panic!("failed to create fixture file {}: {err}", path.display());
                    }
                }
            });
        }
    });

    dir
}

fn bench_dir_read_1k_full(c: &mut Criterion) {
    let fixture = create_populated_dir(1_000);
    let dir_path = fixture.path();
    let interner = ExtInterner::new();
    let current_gen = AtomicU64::new(1);

    let mut group = c.benchmark_group("dir_read_1k_full");
    group.sample_size(50);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));

    group.bench_function("stream_1000_entries_full", |b| {
        b.iter(|| {
            let (tx, rx) = unbounded::<DirChunk>();
            let count = match stream_directory(
                black_box(dir_path),
                &interner,
                ReadOptions::default(),
                1,
                &current_gen,
                &tx,
            ) {
                Ok(count) => count,
                Err(err) => panic!("1k directory stream failed: {err}"),
            };
            drop(tx);
            let chunks = rx.iter().count();
            black_box((count, chunks))
        });
    });

    group.finish();
}

fn bench_dir_read_50k_first_chunk(c: &mut Criterion) {
    let fixture = create_populated_dir(50_000);
    let dir_path = fixture.path();
    let interner = ExtInterner::new();

    let mut group = c.benchmark_group("dir_read_50k_first_chunk");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));

    group.bench_function("stream_50000_entries_first_chunk_256", |b| {
        b.iter_custom(|iters| {
            let mut total_elapsed = Duration::ZERO;
            let interner_ref = &interner;
            let opts = ReadOptions::default();

            for _ in 0..iters {
                let (tx, rx) = bounded::<DirChunk>(2);
                let current_gen = AtomicU64::new(1);
                let gen_ref = &current_gen;

                let elapsed = thread::scope(|scope| {
                    let started = Instant::now();
                    let worker = scope.spawn(move || {
                        let sender = tx;
                        stream_directory(dir_path, interner_ref, opts, 1, gen_ref, &sender)
                    });

                    let first_chunk = match rx.recv() {
                        Ok(chunk) => chunk,
                        Err(err) => panic!("failed to receive first 256-entry chunk: {err}"),
                    };
                    let first_chunk_time = started.elapsed();

                    assert_eq!(first_chunk.entries.len(), opts.first_chunk_size);
                    black_box(&first_chunk);

                    // Cancel remaining entries outside the timed first-chunk window.
                    current_gen.store(2, Ordering::Relaxed);
                    drop(rx);
                    let _ = worker.join();
                    first_chunk_time
                });

                total_elapsed += elapsed;
            }

            total_elapsed
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_dir_read_1k_full,
    bench_dir_read_50k_first_chunk
);
criterion_main!(benches);
