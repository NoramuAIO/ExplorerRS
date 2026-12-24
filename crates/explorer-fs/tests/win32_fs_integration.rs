//! Integration tests for Win32 directory streaming, watching, drive enumeration, and known folders.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, TryRecvError, bounded, unbounded};
use explorer_fs::{
    DirChunk, DirWatcher, DriveKind, EntryFlags, ExtId, ExtInterner, FsError, QuickAccessKind,
    ReadOptions, WatchEvent, known_quick_access_dirs, list_drives, stream_directory,
    to_extended_win32_path,
};
use tempfile::TempDir;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, SetFileAttributesW,
};
use windows::core::PCWSTR;

fn set_win32_attributes(path: &Path, attrs: FILE_FLAGS_AND_ATTRIBUTES) {
    let wide = to_extended_win32_path(path);
    #[expect(
        unsafe_code,
        reason = "Test helper sets Win32 hidden/system attributes on temporary fixture files"
    )]
    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer produced by `to_extended_win32_path`
    // and remains valid for the duration of the `SetFileAttributesW` call.
    let result = unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), attrs) };
    assert!(
        result.is_ok(),
        "SetFileAttributesW failed for {}: {result:?}",
        path.display()
    );
}

#[test]
fn stream_directory_emits_first_chunk_early_then_final_chunk_and_skips_dot_entries() {
    let tmp = TempDir::new().unwrap();
    for idx in 0..600_usize {
        let ext = if idx % 2 == 0 { "txt" } else { "TXT" };
        let file_path = tmp.path().join(format!("File_{idx:03}.{ext}"));
        fs::write(&file_path, b"hello").unwrap();
    }

    let interner = ExtInterner::new();
    let current_gen = AtomicU64::new(42);
    let (tx, rx) = unbounded::<DirChunk>();

    let opts = ReadOptions::default();
    assert_eq!(opts.first_chunk_size, 256);
    assert_eq!(opts.chunk_size, 2048);
    assert!(!opts.include_hidden);
    assert!(!opts.include_system);

    let count = stream_directory(tmp.path(), &interner, opts, 42, &current_gen, &tx).unwrap();
    drop(tx);

    let chunks: Vec<DirChunk> = rx.iter().collect();
    assert_eq!(count, 600);
    assert_eq!(chunks.len(), 2);

    assert_eq!(chunks[0].generation, 42);
    assert_eq!(chunks[0].entries.len(), 256);
    assert!(!chunks[0].is_final);

    assert_eq!(chunks[1].generation, 42);
    assert_eq!(chunks[1].entries.len(), 344);
    assert!(chunks[1].is_final);

    let expected_ext = interner.intern("txt");
    let mut seen_names = HashSet::with_capacity(600);
    for entry in chunks.iter().flat_map(|chunk| chunk.entries.iter()) {
        assert_ne!(entry.name.as_str(), ".");
        assert_ne!(entry.name.as_str(), "..");
        assert_eq!(entry.name_fold.as_str(), entry.name.to_lowercase());
        assert_eq!(entry.ext_id, expected_ext);
        assert_eq!(entry.size, 5);
        assert!(entry.modified_ns > 0);
        assert!(entry.created_ns > 0);
        assert!(!entry.flags.is_dir());
        assert!(seen_names.insert(entry.name.clone()));
    }
    assert_eq!(seen_names.len(), 600);
}

#[test]
fn stream_directory_skips_extensions_and_zeroes_size_for_directories() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir(tmp.path().join("folder.with.ext")).unwrap();
    fs::write(tmp.path().join("Report.PDF"), b"twelve bytes").unwrap();
    fs::write(tmp.path().join("README"), b"abc").unwrap();
    fs::write(tmp.path().join(".gitignore"), b"target/").unwrap();

    let interner = ExtInterner::new();
    let current_gen = AtomicU64::new(1);
    let (tx, rx) = unbounded();

    let total = stream_directory(
        tmp.path(),
        &interner,
        ReadOptions::default(),
        1,
        &current_gen,
        &tx,
    )
    .unwrap();
    drop(tx);

    let entries: Vec<_> = rx.iter().flat_map(|c| c.entries).collect();
    assert_eq!(total, 4);
    assert_eq!(entries.len(), 4);

    let folder = entries
        .iter()
        .find(|e| e.name.as_str() == "folder.with.ext")
        .unwrap();
    assert!(folder.flags.is_dir());
    assert_eq!(folder.ext_id, ExtId::NONE);
    assert_eq!(folder.size, 0);

    let report = entries
        .iter()
        .find(|e| e.name.as_str() == "Report.PDF")
        .unwrap();
    assert!(!report.flags.is_dir());
    assert_eq!(report.name_fold.as_str(), "report.pdf");
    assert_eq!(interner.resolve(report.ext_id).as_deref(), Some("pdf"));
    assert_eq!(report.size, 12);

    let readme = entries
        .iter()
        .find(|e| e.name.as_str() == "README")
        .unwrap();
    assert_eq!(readme.ext_id, ExtId::NONE);

    let dotfile = entries
        .iter()
        .find(|e| e.name.as_str() == ".gitignore")
        .unwrap();
    assert_eq!(dotfile.ext_id, ExtId::NONE);
}

#[test]
fn stream_directory_emits_final_chunk_for_empty_directory() {
    let tmp = TempDir::new().unwrap();
    let interner = ExtInterner::new();
    let current_gen = AtomicU64::new(9);
    let (tx, rx) = unbounded();

    let total = stream_directory(
        tmp.path(),
        &interner,
        ReadOptions::default(),
        9,
        &current_gen,
        &tx,
    )
    .unwrap();
    drop(tx);

    let chunks: Vec<_> = rx.iter().collect();
    assert_eq!(total, 0);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].generation, 9);
    assert_eq!(chunks[0].entries, Vec::new());
    assert!(chunks[0].is_final);
}

#[test]
fn stream_directory_cancels_mid_scan_when_generation_changes() {
    let tmp = TempDir::new().unwrap();
    for idx in 0..1000_usize {
        fs::write(tmp.path().join(format!("item_{idx:04}.dat")), b"x").unwrap();
    }

    let interner = Arc::new(ExtInterner::new());
    let current_gen = Arc::new(AtomicU64::new(7));
    let (tx, rx) = bounded::<DirChunk>(1);

    let worker_dir = tmp.path().to_path_buf();
    let worker_interner = Arc::clone(&interner);
    let worker_gen = Arc::clone(&current_gen);
    let handle = thread::spawn(move || {
        let opts = ReadOptions {
            first_chunk_size: 64,
            chunk_size: 64,
            include_hidden: false,
            include_system: false,
        };
        stream_directory(&worker_dir, &worker_interner, opts, 7, &worker_gen, &tx)
    });

    let first_chunk = rx.recv().unwrap();
    assert_eq!(first_chunk.generation, 7);
    assert_eq!(first_chunk.entries.len(), 64);
    assert!(!first_chunk.is_final);

    // Bump the active generation while keeping `rx` alive and draining so cancellation
    // must be detected via `current_gen` rather than channel disconnection.
    current_gen.store(8, Ordering::Relaxed);
    let mut received = first_chunk.entries.len();
    for chunk in rx {
        received += chunk.entries.len();
    }

    let result = handle.join().unwrap();
    assert!(matches!(result, Err(FsError::Cancelled)));
    assert!(received < 1000);

    // A scan invoked with a stale generation immediately returns `FsError::Cancelled`.
    let (tx2, rx2) = unbounded();
    let stale = stream_directory(
        tmp.path(),
        &interner,
        ReadOptions::default(),
        7,
        &current_gen,
        &tx2,
    );
    drop(tx2);
    assert!(matches!(stale, Err(FsError::Cancelled)));
    assert!(rx2.try_recv().is_err());
}

#[test]
fn stream_directory_filters_hidden_and_system_entries_unless_enabled() {
    let tmp = TempDir::new().unwrap();
    let visible = tmp.path().join("visible.txt");
    let hidden = tmp.path().join("hidden.txt");
    let system = tmp.path().join("system.txt");
    let hidden_system = tmp.path().join("hidden_system.txt");

    fs::write(&visible, b"v").unwrap();
    fs::write(&hidden, b"h").unwrap();
    fs::write(&system, b"s").unwrap();
    fs::write(&hidden_system, b"hs").unwrap();

    set_win32_attributes(&hidden, FILE_ATTRIBUTE_HIDDEN);
    set_win32_attributes(&system, FILE_ATTRIBUTE_SYSTEM);
    set_win32_attributes(
        &hidden_system,
        FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM,
    );

    let interner = ExtInterner::new();
    let current_gen = AtomicU64::new(1);

    let collect_names = |include_hidden: bool, include_system: bool| -> HashSet<String> {
        let (tx, rx) = unbounded();
        let opts = ReadOptions {
            include_hidden,
            include_system,
            ..ReadOptions::default()
        };
        stream_directory(tmp.path(), &interner, opts, 1, &current_gen, &tx).unwrap();
        drop(tx);
        rx.iter()
            .flat_map(|c| c.entries)
            .map(|e| {
                if e.name.as_str() == "hidden.txt" {
                    assert!(e.flags.contains(EntryFlags::HIDDEN));
                }
                if e.name.as_str() == "system.txt" {
                    assert!(e.flags.contains(EntryFlags::SYSTEM));
                }
                e.name.to_string()
            })
            .collect()
    };

    let default_names = collect_names(false, false);
    assert_eq!(default_names, HashSet::from(["visible.txt".to_owned()]));

    let with_hidden = collect_names(true, false);
    assert_eq!(
        with_hidden,
        HashSet::from(["visible.txt".to_owned(), "hidden.txt".to_owned()])
    );

    let with_system = collect_names(false, true);
    assert_eq!(
        with_system,
        HashSet::from(["visible.txt".to_owned(), "system.txt".to_owned()])
    );

    let with_both = collect_names(true, true);
    assert_eq!(
        with_both,
        HashSet::from([
            "visible.txt".to_owned(),
            "hidden.txt".to_owned(),
            "system.txt".to_owned(),
            "hidden_system.txt".to_owned(),
        ])
    );
}

#[test]
fn stream_directory_handles_drive_root_and_invalid_or_missing_paths() {
    let interner = ExtInterner::new();
    let current_gen = AtomicU64::new(1);

    let (tx_root, rx_root) = unbounded();
    let root_count = stream_directory(
        Path::new(r"C:\"),
        &interner,
        ReadOptions::default(),
        1,
        &current_gen,
        &tx_root,
    )
    .unwrap();
    drop(tx_root);
    let root_chunks: Vec<_> = rx_root.iter().collect();
    assert!(root_chunks.last().is_some_and(|c| c.is_final));
    assert_eq!(
        root_chunks.iter().map(|c| c.entries.len()).sum::<usize>(),
        root_count
    );

    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("does-not-exist");
    let (tx_missing, _rx_missing) = unbounded();
    let missing_err = stream_directory(
        &missing,
        &interner,
        ReadOptions::default(),
        1,
        &current_gen,
        &tx_missing,
    )
    .unwrap_err();
    assert!(matches!(
        missing_err,
        FsError::Win32 {
            api: "FindFirstFileExW",
            ..
        }
    ));

    let (tx_empty, _rx_empty) = unbounded();
    let empty_err = stream_directory(
        Path::new(""),
        &interner,
        ReadOptions::default(),
        1,
        &current_gen,
        &tx_empty,
    )
    .unwrap_err();
    assert!(matches!(empty_err, FsError::InvalidPath(_)));
}

#[test]
fn list_drives_returns_at_least_one_fixed_drive_with_capacity() {
    let drives = list_drives().unwrap();
    assert_ne!(drives, Vec::new());

    let fixed_drives: Vec<_> = drives
        .iter()
        .filter(|drive| drive.kind == DriveKind::Fixed)
        .collect();
    assert!(
        !fixed_drives.is_empty(),
        "expected at least one DriveKind::Fixed drive, found: {drives:?}"
    );
    assert!(
        fixed_drives.iter().any(|drive| {
            drive.total_bytes > 0
                && drive.free_bytes <= drive.total_bytes
                && !drive.fs_name.is_empty()
                && drive.root.to_string_lossy().ends_with(r":\")
        }),
        "expected at least one mounted fixed drive with total_bytes > 0: {fixed_drives:?}"
    );
}

#[test]
fn known_quick_access_dirs_returns_desktop_downloads_and_documents() {
    let dirs = known_quick_access_dirs();
    let required = [
        QuickAccessKind::Desktop,
        QuickAccessKind::Downloads,
        QuickAccessKind::Documents,
    ];

    for kind in required {
        let entry = dirs.iter().find(|(k, _)| *k == kind);
        assert!(
            entry.is_some(),
            "expected known_quick_access_dirs() to include {kind:?}, got: {dirs:?}"
        );
        if let Some((_, path)) = entry {
            assert!(!path.as_os_str().is_empty());
            assert!(
                path.is_dir(),
                "expected known folder {kind:?} at `{}` to be an existing directory",
                path.display()
            );
        }
    }
}

#[test]
fn watcher_coalesces_rapid_burst_into_bounded_events() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    let (tx, rx) = unbounded::<WatchEvent>();

    let watcher = DirWatcher::start(root.clone(), Duration::from_millis(50), tx).unwrap();

    let expected: HashSet<String> = (0..50_usize)
        .map(|idx| format!("burst_{idx:02}.txt"))
        .collect();
    for name in &expected {
        fs::write(root.join(name), b"payload").unwrap();
    }

    let deadline = Instant::now() + Duration::from_millis(500);
    let mut events_received = 0_usize;
    let mut seen_paths = HashSet::with_capacity(50);

    let first = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .expect("expected WatchEvent::Changed within 500 ms of burst");
    match first {
        WatchEvent::Changed {
            root: event_root,
            rel_paths,
        } => {
            assert_eq!(event_root, root);
            assert_ne!(rel_paths, Vec::<&str>::new());
            let unique_in_batch: HashSet<_> = rel_paths.iter().collect();
            assert_eq!(
                unique_in_batch.len(),
                rel_paths.len(),
                "single debounced WatchEvent::Changed must not contain duplicate paths"
            );
            for path in rel_paths {
                seen_paths.insert(path.to_string());
            }
        }
        WatchEvent::RescanRequired { .. } => {
            panic!("unexpected RescanRequired for small 50-file burst");
        }
    }
    events_received += 1;

    while seen_paths.len() < expected.len() && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok(WatchEvent::Changed {
                root: event_root,
                rel_paths,
            }) => {
                assert_eq!(event_root, root);
                events_received += 1;
                let unique_in_batch: HashSet<_> = rel_paths.iter().collect();
                assert_eq!(unique_in_batch.len(), rel_paths.len());
                for path in rel_paths {
                    seen_paths.insert(path.to_string());
                }
            }
            Ok(WatchEvent::RescanRequired { .. }) => {
                panic!("unexpected RescanRequired for small 50-file burst");
            }
            Err(_) => break,
        }
    }

    watcher.stop();

    assert!(
        events_received < 15,
        "expected burst of 50 files to coalesce into far fewer than 50 events, got {events_received}"
    );
    assert_eq!(
        seen_paths, expected,
        "expected all 50 burst filenames to be reported across coalesced events"
    );
}

#[test]
fn watcher_stops_cleanly_within_100ms_without_blocking() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();

    let (tx_stop, _rx_stop) = unbounded::<WatchEvent>();
    let watcher_stop = DirWatcher::start(root.clone(), Duration::from_millis(50), tx_stop).unwrap();
    let stop_start = Instant::now();
    watcher_stop.stop();
    let stop_elapsed = stop_start.elapsed();
    assert!(
        stop_elapsed < Duration::from_millis(100),
        "DirWatcher::stop() took {stop_elapsed:?}, expected < 100 ms"
    );

    let (tx_drop, _rx_drop) = unbounded::<WatchEvent>();
    let watcher_drop = DirWatcher::start(root.clone(), Duration::from_millis(50), tx_drop).unwrap();
    let drop_start = Instant::now();
    drop(watcher_drop);
    let drop_elapsed = drop_start.elapsed();
    assert!(
        drop_elapsed < Duration::from_millis(100),
        "dropping DirWatcher took {drop_elapsed:?}, expected < 100 ms"
    );

    // Stopping during a long (5 s) active debounce window must still exit promptly (< 100 ms).
    let (tx_debouncing, _rx_debouncing) = unbounded::<WatchEvent>();
    let watcher_debouncing =
        DirWatcher::start(root.clone(), Duration::from_secs(5), tx_debouncing).unwrap();
    fs::write(root.join("pending_debounce.txt"), b"trigger").unwrap();
    thread::sleep(Duration::from_millis(15));
    let debounce_stop_start = Instant::now();
    watcher_debouncing.stop();
    let debounce_stop_elapsed = debounce_stop_start.elapsed();
    assert!(
        debounce_stop_elapsed < Duration::from_millis(100),
        "stopping DirWatcher during pending debounce took {debounce_stop_elapsed:?}, expected < 100 ms"
    );
}

#[test]
fn watcher_detects_repeated_modifications_rename_and_delete() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    let (tx, rx) = unbounded::<WatchEvent>();

    let watcher = DirWatcher::start(root.clone(), Duration::from_millis(50), tx).unwrap();

    let initial = root.join("draft.txt");
    for idx in 0..20_u8 {
        fs::write(&initial, [idx; 16]).unwrap();
    }

    let renamed = root.join("final.txt");
    fs::rename(&initial, &renamed).unwrap();
    fs::remove_file(&renamed).unwrap();

    let deadline = Instant::now() + Duration::from_millis(500);
    let mut seen = HashSet::new();
    while !(seen.contains("draft.txt") && seen.contains("final.txt")) && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(event) = rx.recv_timeout(remaining) else {
            break;
        };
        if let WatchEvent::Changed {
            root: event_root,
            rel_paths,
        } = event
        {
            assert_eq!(event_root, root);
            for p in rel_paths {
                seen.insert(p.to_string());
            }
        }
    }

    watcher.stop();
    assert!(seen.contains("draft.txt"), "missing draft.txt in {seen:?}");
    assert!(seen.contains("final.txt"), "missing final.txt in {seen:?}");
}

#[test]
fn watcher_rejects_empty_missing_and_file_paths() {
    let (tx, _rx) = unbounded::<WatchEvent>();
    let empty_err = DirWatcher::start(PathBuf::new(), Duration::from_millis(50), tx.clone());
    assert!(matches!(empty_err, Err(FsError::InvalidPath(_))));

    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("does-not-exist");
    let missing_err = DirWatcher::start(missing, Duration::from_millis(50), tx.clone());
    assert!(matches!(
        missing_err,
        Err(FsError::Win32 {
            api: "CreateFileW",
            ..
        })
    ));

    let file_path = tmp.path().join("regular.txt");
    fs::write(&file_path, b"not a dir").unwrap();
    let file_err = DirWatcher::start(file_path, Duration::from_millis(50), tx);
    assert!(matches!(
        file_err,
        Err(FsError::Win32 {
            api: "ReadDirectoryChangesW",
            ..
        })
    ));
}

#[test]
fn watcher_handles_duration_max_debounce_without_panicking() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    let (tx, rx) = unbounded::<WatchEvent>();

    let watcher = DirWatcher::start(root.clone(), Duration::MAX, tx).unwrap();
    fs::write(root.join("huge_debounce.txt"), b"trigger").unwrap();

    // If the worker thread panicked on `Instant::now() + Duration::MAX`, `tx` would drop and
    // `rx.recv_timeout` would return `Disconnected` instead of `Timeout`.
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(50)),
        Err(RecvTimeoutError::Timeout),
        "watcher worker must remain alive without panicking on Duration::MAX debounce"
    );

    let stop_start = Instant::now();
    watcher.stop();
    let stop_elapsed = stop_start.elapsed();
    assert!(
        stop_elapsed < Duration::from_millis(500),
        "stopping Duration::MAX watcher took {stop_elapsed:?}, expected < 500 ms"
    );
    assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
}
