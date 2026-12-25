//! Integration tests for `SearchBackend` and `ParallelWin32Backend`.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::unbounded;
use explorer_fs::{EntryFlags, ExtInterner};
use explorer_search::{
    HotMemoryIndexBackend, ParallelWin32Backend, SearchBackend, SearchCoordinator, SearchHit,
    parse_query, should_descend,
};
use tempfile::tempdir;

#[test]
fn finds_nested_files_with_fuzzy_scoring_and_ext_filter() {
    let dir = tempdir().expect("tempdir");
    let nested = dir.path().join("src").join("nested");
    fs::create_dir_all(&nested).expect("create nested dirs");

    fs::write(nested.join("report_final.rs"), b"fn main() {}").expect("write rs");
    fs::write(nested.join("report_final.txt"), b"notes").expect("write txt");
    fs::write(dir.path().join("other.rs"), b"fn other() {}").expect("write other");

    let interner = Arc::new(ExtInterner::new());
    let backend = ParallelWin32Backend::new(interner, 4).expect("backend");
    assert_eq!(backend.name(), "parallel-win32");
    assert!(backend.supports_scope(dir.path()));

    let query = parse_query("repfin ext:rs", 0);
    let cancel = AtomicBool::new(false);
    let (tx, rx) = unbounded::<SearchHit>();

    let stats = backend
        .search(&query, dir.path(), &cancel, &tx)
        .expect("search succeeds");
    drop(tx);

    let hits: Vec<SearchHit> = rx.iter().collect();
    assert!(!stats.cancelled);
    assert!(stats.scanned >= 3);
    assert_eq!(stats.matched, 1);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name.as_str(), "report_final.rs");
    assert!(hits[0].score > 0);
    assert!(
        hits[0]
            .path
            .ends_with(Path::new("src/nested/report_final.rs"))
    );
}

#[test]
fn stops_immediately_when_cancel_flag_is_set() {
    let dir = tempdir().expect("tempdir");
    for i in 0..20 {
        fs::write(dir.path().join(format!("item_{i}.txt")), b"data").expect("write");
    }

    let interner = Arc::new(ExtInterner::new());
    let backend = ParallelWin32Backend::new(interner, 2).expect("backend");
    let query = parse_query("item", 0);
    let cancel = AtomicBool::new(true);
    let (tx, rx) = unbounded::<SearchHit>();

    let stats = backend
        .search(&query, dir.path(), &cancel, &tx)
        .expect("search returns cleanly on cancel");
    drop(tx);

    assert!(stats.cancelled);
    assert_eq!(stats.matched, 0);
    assert_eq!(rx.len(), 0);
}

#[test]
fn does_not_recurse_into_directory_symlinks_or_junctions() {
    assert!(should_descend(EntryFlags::DIR));
    assert!(!should_descend(EntryFlags::DIR | EntryFlags::REPARSE));
    assert!(!should_descend(EntryFlags::DIR | EntryFlags::SYMLINK));
    assert!(!should_descend(
        EntryFlags::DIR | EntryFlags::REPARSE | EntryFlags::SYMLINK
    ));
    assert!(!should_descend(EntryFlags::EMPTY));

    let dir = tempdir().expect("tempdir");
    let sub = dir.path().join("sub");
    fs::create_dir_all(&sub).expect("create sub");
    fs::write(sub.join("target_file.txt"), b"hello").expect("write target");

    let loop_link = sub.join("loop_to_parent");
    #[cfg(windows)]
    let symlink_created = std::os::windows::fs::symlink_dir(dir.path(), &loop_link).is_ok();
    #[cfg(not(windows))]
    let symlink_created = false;

    if !symlink_created {
        // Host lacks symlink creation privilege; `should_descend` unit check above still pins
        // the reparse/symlink cycle guard.
        return;
    }

    let interner = Arc::new(ExtInterner::new());
    let backend = ParallelWin32Backend::new(interner, 4).expect("backend");
    let query = parse_query("target_file", 0);
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = unbounded::<SearchHit>();

    // Must terminate quickly without infinite recursion, and must only find `target_file.txt` once.
    let (done_tx, done_rx) = unbounded();
    let dir_path = dir.path().to_path_buf();
    let thread_cancel = Arc::clone(&cancel);
    std::thread::spawn(move || {
        let res = backend.search(&query, &dir_path, &thread_cancel, &tx);
        let _ = done_tx.send(res);
    });

    let stats = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("search must not hang on directory symlink cycle")
        .expect("search succeeds");
    let hits: Vec<SearchHit> = rx.iter().collect();

    assert!(!stats.cancelled);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name.as_str(), "target_file.txt");
    assert!(!cancel.load(Ordering::Relaxed));
}

#[test]
fn stays_at_zero_bytes_until_first_root_indexed() {
    let interner = Arc::new(ExtInterner::new());
    let index = HotMemoryIndexBackend::new(interner, 8 * 1024 * 1024);
    assert_eq!(index.estimated_bytes(), 0);
}

#[test]
fn enforces_byte_budget_by_evicting_oldest_subtree() {
    let root_a = tempdir().expect("tempdir a");
    let root_b = tempdir().expect("tempdir b");
    let root_c = tempdir().expect("tempdir c");

    for (tag, dir) in [("alpha", &root_a), ("bravo", &root_b), ("charlie", &root_c)] {
        for i in 0..250 {
            fs::write(
                dir.path()
                    .join(format!("{tag}_{i:03}_x{i:03}_budget_entry_longname.txt")),
                b"payload",
            )
            .expect("write file");
        }
    }

    let interner = Arc::new(ExtInterner::new());
    let cap_bytes = 64 * 1024;
    let index = HotMemoryIndexBackend::new(interner, cap_bytes);

    let count_a = index.index_root(root_a.path()).expect("index a");
    assert_eq!(count_a, 250);
    assert!(index.estimated_bytes() <= cap_bytes);

    std::thread::sleep(Duration::from_millis(5));
    let count_b = index.index_root(root_b.path()).expect("index b");
    assert_eq!(count_b, 250);
    assert!(index.estimated_bytes() <= cap_bytes);

    std::thread::sleep(Duration::from_millis(5));
    let count_c = index.index_root(root_c.path()).expect("index c");
    assert_eq!(count_c, 250);
    assert!(
        index.estimated_bytes() <= cap_bytes,
        "estimated_bytes {} exceeded cap {}",
        index.estimated_bytes(),
        cap_bytes
    );
    assert!(!index.supports_scope(root_a.path()));
    assert!(index.supports_scope(root_c.path()));
}

#[test]
fn reflects_live_file_creation_via_dir_watcher() {
    let dir = tempdir().expect("tempdir");
    let nested = dir.path().join("nested").join("deep");
    fs::create_dir_all(&nested).expect("create nested dir");
    fs::write(dir.path().join("existing.txt"), b"init").expect("write existing");

    let interner = Arc::new(ExtInterner::new());
    let index = HotMemoryIndexBackend::new(interner, 8 * 1024 * 1024);
    index.index_root(dir.path()).expect("index root");

    fs::write(dir.path().join("yeni_rapor.pdf"), b"pdf").expect("write yeni_rapor.pdf");
    fs::write(nested.join("nested_rapor.pdf"), b"pdf").expect("write nested_rapor.pdf");

    let query = parse_query("rapor", 0);
    let cancel = AtomicBool::new(false);
    let deadline = std::time::Instant::now() + Duration::from_millis(1000);

    loop {
        let (tx, rx) = unbounded();
        index
            .search(&query, dir.path(), &cancel, &tx)
            .expect("search hot index");
        drop(tx);
        let hits: Vec<SearchHit> = rx.iter().collect();
        let has_root = hits.iter().any(|h| h.name.as_str() == "yeni_rapor.pdf");
        let has_nested = hits.iter().any(|h| h.name.as_str() == "nested_rapor.pdf");
        if has_root && has_nested {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "live file creations (`yeni_rapor.pdf`={has_root}, `nested_rapor.pdf`={has_nested}) were not reflected within 1000 ms"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn cancels_mid_flight_after_first_hit_on_bounded_channel() {
    let dir = tempdir().expect("tempdir");
    for i in 0..100 {
        fs::write(dir.path().join(format!("bounded_item_{i:03}.txt")), b"data").expect("write");
    }

    let interner = Arc::new(ExtInterner::new());
    let coordinator =
        SearchCoordinator::new(interner, 8 * 1024 * 1024).expect("create coordinator");

    let (tx, rx) = crossbeam_channel::bounded::<SearchHit>(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let handle =
        coordinator.start_search_with_cancel("bounded_item", dir.path(), tx, Arc::clone(&cancel));

    let first_hit = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive first hit");
    assert!(first_hit.name.as_str().starts_with("bounded_item_"));

    cancel.store(true, Ordering::Release);
    drop(rx);

    let stats = handle
        .wait()
        .expect("search returns cleanly on mid-flight cancel");
    assert!(stats.cancelled);
}

#[test]
fn starting_new_search_cancels_previous_generation_token() {
    let dir = tempdir().expect("tempdir");
    for i in 0..50 {
        fs::write(dir.path().join(format!("item_{i}.txt")), b"data").expect("write");
    }

    let interner = Arc::new(ExtInterner::new());
    let coordinator =
        SearchCoordinator::new(interner, 8 * 1024 * 1024).expect("create coordinator");

    let (tx1, _rx1) = unbounded();
    let handle1 = coordinator.start_search("item", dir.path(), tx1);
    assert!(!handle1.is_cancelled());

    let (tx2, rx2) = unbounded();
    let handle2 = coordinator.start_search("item_1", dir.path(), tx2);

    assert!(handle1.is_cancelled());
    assert!(!handle2.is_cancelled());
    assert!(handle2.generation() > handle1.generation());

    let _ = handle1.wait();
    let stats2 = handle2.wait().expect("second search completes");
    assert!(!stats2.cancelled);
    assert!(stats2.matched > 0);
    assert!(rx2.iter().next().is_some());
}
