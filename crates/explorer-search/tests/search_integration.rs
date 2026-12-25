//! Integration tests for `SearchBackend` and `ParallelWin32Backend`.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::unbounded;
use explorer_fs::{EntryFlags, ExtInterner};
use explorer_search::{
    ParallelWin32Backend, SearchBackend, SearchHit, parse_query, should_descend,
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
