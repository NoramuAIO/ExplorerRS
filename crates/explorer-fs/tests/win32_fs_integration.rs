//! Integration tests for Win32 directory streaming, watching, drive enumeration, and known folders.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, TryRecvError, bounded, unbounded};
use explorer_fs::{
    CredentialStore, DirChunk, DirWatcher, DriveKind, EntryFlags, ExtId, ExtInterner, FsError,
    MemoryCredentialStore, QuickAccessKind, ReadOptions, ShellOpKind, ShellOpWorker, WatchEvent,
    WindowsCredentialStore, extract_zip_entries, known_quick_access_dirs, list_drives,
    list_zip_dir, move_cross_volume_safe, move_same_volume_atomic, open_properties_dialog,
    replace_file_atomic, stream_directory, system_ui_language_id, to_extended_win32_path,
};
use tempfile::TempDir;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ,
    LockFile, SetFileAttributesW, UnlockFile,
};
use windows::core::PCWSTR;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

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
fn stream_directory_cancels_promptly_when_bounded_channel_is_full() {
    let tmp = TempDir::new().unwrap();
    for idx in 0..80_usize {
        fs::write(tmp.path().join(format!("queued_{idx:03}.txt")), b"data").unwrap();
    }

    let interner = Arc::new(ExtInterner::new());
    let current_gen = Arc::new(AtomicU64::new(11));
    let (tx, _rx) = bounded::<DirChunk>(1);

    let worker_dir = tmp.path().to_path_buf();
    let worker_interner = Arc::clone(&interner);
    let worker_gen = Arc::clone(&current_gen);
    let handle = thread::spawn(move || {
        let opts = ReadOptions {
            first_chunk_size: 8,
            chunk_size: 8,
            include_hidden: false,
            include_system: false,
        };
        stream_directory(&worker_dir, &worker_interner, opts, 11, &worker_gen, &tx)
    });

    // Give the worker enough time to fill the capacity-1 channel and block on the second chunk
    // while `_rx` remains alive and undrained.
    thread::sleep(Duration::from_millis(30));
    let cancel_start = Instant::now();
    current_gen.store(12, Ordering::Relaxed);

    let result = handle.join().unwrap();
    let cancel_elapsed = cancel_start.elapsed();
    assert!(matches!(result, Err(FsError::Cancelled)));
    assert!(
        cancel_elapsed < Duration::from_millis(500),
        "bounded-channel cancellation took {cancel_elapsed:?}, expected < 500 ms"
    );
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

#[test]
fn move_same_volume_atomic_renames_file_and_rejects_existing_destination() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("source.txt");
    let dst = tmp.path().join("renamed.txt");
    fs::write(&src, b"original-payload").unwrap();

    move_same_volume_atomic(&src, &dst).unwrap();
    assert!(!src.exists());
    assert_eq!(fs::read(&dst).unwrap(), b"original-payload");

    // Attempting to move onto an existing destination must fail and leave BOTH files intact.
    let second_src = tmp.path().join("second.txt");
    fs::write(&second_src, b"must-not-clobber").unwrap();

    let err = move_same_volume_atomic(&second_src, &dst).unwrap_err();
    assert!(
        matches!(err, FsError::Win32 { .. } | FsError::Io { .. }),
        "expected Win32 or Io error on collision, got: {err:?}"
    );
    assert_eq!(fs::read(&second_src).unwrap(), b"must-not-clobber");
    assert_eq!(fs::read(&dst).unwrap(), b"original-payload");
}

#[test]
fn replace_file_atomic_replaces_existing_destination_atomically() {
    let tmp = TempDir::new().unwrap();
    let dst = tmp.path().join("settings.toml");
    let staged = tmp.path().join("settings.toml.tmp");
    fs::write(&dst, b"locale = \"en\"\n").unwrap();
    fs::write(&staged, b"locale = \"tr\"\n").unwrap();

    replace_file_atomic(&staged, &dst).unwrap();
    assert!(!staged.exists());
    assert_eq!(fs::read(&dst).unwrap(), b"locale = \"tr\"\n");

    // Also works when destination does not yet exist.
    let fresh_staged = tmp.path().join("new.toml.tmp");
    let fresh_dst = tmp.path().join("new.toml");
    fs::write(&fresh_staged, b"fresh = true\n").unwrap();
    replace_file_atomic(&fresh_staged, &fresh_dst).unwrap();
    assert!(!fresh_staged.exists());
    assert_eq!(fs::read(&fresh_dst).unwrap(), b"fresh = true\n");
}

#[test]
fn move_cross_volume_safe_preserves_bytes_and_rejects_existing_destination() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src_dir");
    let dst_dir = tmp.path().join("dst_dir");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let payload: Vec<u8> = (0..131_072_usize)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let src = src_dir.join("archive.bin");
    let dst = dst_dir.join("archive.bin");
    fs::write(&src, &payload).unwrap();

    move_cross_volume_safe(&src, &dst).unwrap();
    assert!(!src.exists());
    assert_eq!(fs::read(&dst).unwrap(), payload);

    // No orphan temp files should remain in dst_dir.
    let dst_entries: Vec<_> = fs::read_dir(&dst_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(dst_entries, vec!["archive.bin".to_owned()]);

    // Existing destination must never be clobbered, and source + no orphan temp files remain.
    let collider = src_dir.join("collider.bin");
    fs::write(&collider, b"different-data").unwrap();
    let err = move_cross_volume_safe(&collider, &dst).unwrap_err();
    assert!(
        matches!(err, FsError::Io { .. } | FsError::Win32 { .. }),
        "expected Io or Win32 error when destination exists, got: {err:?}"
    );
    assert_eq!(fs::read(&collider).unwrap(), b"different-data");
    assert_eq!(fs::read(&dst).unwrap(), payload);

    let dst_entries_after: Vec<_> = fs::read_dir(&dst_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(dst_entries_after, vec!["archive.bin".to_owned()]);
}

#[test]
fn move_cross_volume_safe_cleans_up_temp_file_when_source_read_fails_mid_copy() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src_dir");
    let dst_dir = tmp.path().join("dst_dir");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let src = src_dir.join("locked.bin");
    let dst = dst_dir.join("locked.bin");
    fs::write(&src, [0xAB_u8; 4096]).unwrap();

    // Lock the full 4096-byte range of `src` via Win32 `LockFile` so `move_cross_volume_safe`
    // opens `src`, creates the sibling temp file, and then fails during `io::copy` with
    // `ERROR_LOCK_VIOLATION`.
    let lock_holder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&src)
        .unwrap();
    let raw_handle = HANDLE(lock_holder.as_raw_handle());
    #[expect(
        unsafe_code,
        reason = "Test locks a byte range on a fixture file to force a mid-copy read error"
    )]
    // SAFETY: `raw_handle` is owned by `lock_holder`, which remains open until after `UnlockFile`.
    unsafe { LockFile(raw_handle, 0, 0, 4096, 0) }.unwrap();

    let err = move_cross_volume_safe(&src, &dst).unwrap_err();
    assert!(
        matches!(err, FsError::Io { .. }),
        "expected Io error on locked source read, got: {err:?}"
    );

    #[expect(
        unsafe_code,
        reason = "Test unlocks the fixture file byte range before releasing handle"
    )]
    // SAFETY: Matches the exact range locked on `raw_handle` above while `lock_holder` is alive.
    unsafe { UnlockFile(raw_handle, 0, 0, 4096, 0) }.unwrap();
    drop(lock_holder);

    assert!(!dst.exists(), "failed copy must not create destination");
    assert_eq!(fs::read(&src).unwrap(), [0xAB_u8; 4096]);

    // Destination directory must contain zero orphan `.explorerrs-tmp-*` files.
    let dst_entries: Vec<_> = fs::read_dir(&dst_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(dst_entries, Vec::<String>::new());
}

fn create_ntfs_junction(link: &Path, target: &Path) -> io::Result<()> {
    let output = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "mklink /J failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

#[test]
fn move_cross_volume_safe_rejects_directories_junctions_and_symlinks_with_invalid_input() {
    let tmp = TempDir::new().unwrap();
    let dst_dir = tmp.path().join("dst_dir");
    fs::create_dir_all(&dst_dir).unwrap();

    // 1. Plain directory must be rejected with `ErrorKind::InvalidInput`.
    let plain_dir = tmp.path().join("plain_dir");
    fs::create_dir(&plain_dir).unwrap();
    fs::write(plain_dir.join("child.txt"), b"stay").unwrap();
    let dst_plain = dst_dir.join("plain_out");
    let err_dir = move_cross_volume_safe(&plain_dir, &dst_plain).unwrap_err();
    match err_dir {
        FsError::Io { source, .. } => assert_eq!(
            source.kind(),
            io::ErrorKind::InvalidInput,
            "expected InvalidInput for directory, got {source:?}"
        ),
        other => panic!("expected FsError::Io(InvalidInput) for directory, got {other:?}"),
    }
    assert!(plain_dir.is_dir());
    assert!(!dst_plain.exists());

    // 2. NTFS directory junction must be rejected with `ErrorKind::InvalidInput`.
    let target_dir = tmp.path().join("junction_target");
    fs::create_dir(&target_dir).unwrap();
    fs::write(target_dir.join("secret.txt"), b"secret-bytes").unwrap();
    let junction_path = tmp.path().join("dir_junction");
    create_ntfs_junction(&junction_path, &target_dir).unwrap();

    let dst_junction = dst_dir.join("junction_out");
    let err_junction = move_cross_volume_safe(&junction_path, &dst_junction).unwrap_err();
    match err_junction {
        FsError::Io { source, .. } => assert_eq!(
            source.kind(),
            io::ErrorKind::InvalidInput,
            "expected InvalidInput for junction, got {source:?}"
        ),
        other => panic!("expected FsError::Io(InvalidInput) for junction, got {other:?}"),
    }
    assert!(fs::symlink_metadata(&junction_path).is_ok());
    assert_eq!(
        fs::read(target_dir.join("secret.txt")).unwrap(),
        b"secret-bytes"
    );
    assert!(!dst_junction.exists());

    // 3. File symlink (when host permits symlink creation without elevation) must be rejected
    //    with `ErrorKind::InvalidInput` without copying target bytes or removing the symlink.
    let target_file = tmp.path().join("real_target.txt");
    fs::write(&target_file, b"symlink-target-payload").unwrap();
    let file_symlink = tmp.path().join("file_link.txt");
    match std::os::windows::fs::symlink_file(&target_file, &file_symlink) {
        Ok(()) => {
            let dst_symlink = dst_dir.join("symlink_out.txt");
            let err_symlink = move_cross_volume_safe(&file_symlink, &dst_symlink).unwrap_err();
            match err_symlink {
                FsError::Io { source, .. } => assert_eq!(
                    source.kind(),
                    io::ErrorKind::InvalidInput,
                    "expected InvalidInput for file symlink, got {source:?}"
                ),
                other => {
                    panic!("expected FsError::Io(InvalidInput) for file symlink, got {other:?}")
                }
            }
            assert!(
                fs::symlink_metadata(&file_symlink)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read(&target_file).unwrap(), b"symlink-target-payload");
            assert!(!dst_symlink.exists());
        }
        Err(err) if err.raw_os_error() == Some(1314) => {
            // ERROR_PRIVILEGE_NOT_HELD: non-elevated Windows without Developer Mode cannot
            // create file symlinks; directory and junction coverage above still runs.
        }
        Err(err) => panic!("unexpected error creating test file symlink: {err:?}"),
    }

    // Zero orphan temp files should remain in `dst_dir`.
    let dst_entries: Vec<_> = fs::read_dir(&dst_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(dst_entries, Vec::<String>::new());

    let _ = fs::remove_dir(&junction_path);
}

#[test]
fn move_cross_volume_safe_rolls_back_destination_when_source_unlink_fails() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src_dir");
    let dst_dir = tmp.path().join("dst_dir");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let src = src_dir.join("pinned.bin");
    let dst = dst_dir.join("pinned.bin");
    let payload = b"must-not-duplicate-on-unlink-failure";
    fs::write(&src, payload).unwrap();

    // Hold `src` open with `FILE_SHARE_READ` ONLY (no `FILE_SHARE_DELETE`) so `File::open(&src)`
    // succeeds during the copy phase, atomic promotion creates `dst`, and `fs::remove_file(&src)`
    // fails with `ERROR_SHARING_VIOLATION`.
    let pin_holder = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&src)
        .unwrap();

    let err = move_cross_volume_safe(&src, &dst).unwrap_err();
    assert!(
        matches!(err, FsError::Io { .. }),
        "expected FsError::Io when unlinking pinned source fails, got: {err:?}"
    );

    drop(pin_holder);

    assert_eq!(
        fs::read(&src).unwrap(),
        payload,
        "source file must remain intact after failed unlink"
    );
    assert!(
        !dst.exists(),
        "destination must be rolled back when source unlink fails"
    );

    let dst_entries: Vec<_> = fs::read_dir(&dst_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        dst_entries,
        Vec::<String>::new(),
        "zero orphan destination or temp files may remain in dst_dir"
    );
}

#[test]
fn system_ui_language_id_returns_nonzero_win32_langid() {
    let lang_id = system_ui_language_id();
    assert_ne!(
        lang_id, 0,
        "GetUserDefaultUILanguage should return non-zero LANGID"
    );
}

#[test]
fn shell_op_worker_spawns_handles_noop_and_validation_and_drops_cleanly() {
    let worker = ShellOpWorker::spawn().unwrap();

    // Empty source batches complete cleanly through the STA worker without triggering GUI dialogs.
    worker
        .submit(
            ShellOpKind::Copy {
                srcs: Vec::new(),
                dst_dir: PathBuf::from(r"C:\"),
            },
            None,
        )
        .unwrap();
    worker
        .submit(ShellOpKind::Recycle { paths: Vec::new() }, None)
        .unwrap();
    worker
        .submit(ShellOpKind::DeletePermanent { paths: Vec::new() }, None)
        .unwrap();

    // Invalid paths and separator-bearing rename targets fail deterministically with InvalidPath.
    let empty_err = worker
        .submit(
            ShellOpKind::Recycle {
                paths: vec![PathBuf::new()],
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(empty_err, FsError::InvalidPath(_)));

    let rename_sep_err = worker
        .submit(
            ShellOpKind::Rename {
                src: PathBuf::from(r"C:\nonexistent.txt"),
                new_name: r"sub\escaped.txt".to_owned(),
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(rename_sep_err, FsError::InvalidPath(_)));

    let drop_start = Instant::now();
    drop(worker);
    let drop_elapsed = drop_start.elapsed();
    assert!(
        drop_elapsed < Duration::from_millis(250),
        "dropping ShellOpWorker took {drop_elapsed:?}, expected < 250 ms"
    );
}

#[test]
fn shell_op_worker_exercises_com_file_operation_headlessly_on_missing_source() {
    let tmp = TempDir::new().unwrap();
    let missing_src = tmp.path().join("definitely-missing-source-file.bin");
    let worker = ShellOpWorker::spawn().unwrap();

    // Passing `Some(0)` exercises the zero-HWND guard, `CoCreateInstance(&FileOperation)`,
    // `SetOperationFlags` (including `FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING`), and
    // `SHCreateItemFromParsingName` without ever reaching `PerformOperations` or opening any UI.
    let recycle_err = worker
        .submit(
            ShellOpKind::Recycle {
                paths: vec![missing_src.clone()],
            },
            Some(0),
        )
        .unwrap_err();
    assert!(
        matches!(
            recycle_err,
            FsError::Win32 {
                api: "SHCreateItemFromParsingName",
                ..
            }
        ),
        "expected SHCreateItemFromParsingName error for missing recycle source, got: {recycle_err:?}"
    );

    let copy_err = worker
        .submit(
            ShellOpKind::Copy {
                srcs: vec![missing_src],
                dst_dir: tmp.path().to_path_buf(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(
            copy_err,
            FsError::Win32 {
                api: "SHCreateItemFromParsingName",
                ..
            }
        ),
        "expected SHCreateItemFromParsingName error for missing copy source, got: {copy_err:?}"
    );
}

#[test]
fn open_properties_dialog_rejects_empty_and_nul_paths() {
    let empty_err = open_properties_dialog(Path::new(""), None).unwrap_err();
    assert!(matches!(empty_err, FsError::InvalidPath(_)));

    let nul_err = open_properties_dialog(Path::new("C:\\bad\0file.txt"), None).unwrap_err();
    assert!(matches!(nul_err, FsError::InvalidPath(_)));
}

fn write_test_zip(
    zip_path: &Path,
    entries: &[(&str, Option<&[u8]>)],
) -> Result<(), Box<dyn std::error::Error>> {
    let file = fs::File::create(zip_path)?;
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default();

    for &(name, contents) in entries {
        if let Some(bytes) = contents {
            writer.start_file(name, options)?;
            writer.write_all(bytes)?;
        } else {
            writer.add_directory(name, options)?;
        }
    }

    writer.finish()?;
    Ok(())
}

#[test]
fn archive_rejects_zip_slip_traversal_entries() {
    let tmp = TempDir::new().unwrap();
    let interner = ExtInterner::new();

    let traversal_cases = [
        ("parent_posix.zip", "../evil.txt"),
        ("parent_win.zip", r"..\evil.txt"),
        ("leading_slash.zip", "/evil.txt"),
        ("drive_prefix.zip", r"C:\evil.txt"),
    ];

    for (zip_name, evil_entry) in traversal_cases {
        let zip_path = tmp.path().join(zip_name);
        write_test_zip(
            &zip_path,
            &[
                (evil_entry, Some(b"pwned")),
                ("subdir/good.txt", Some(b"safe")),
            ],
        )
        .unwrap();

        let list_err = list_zip_dir(&zip_path, "", &interner).unwrap_err();
        assert!(
            matches!(list_err, FsError::InvalidPath(_)),
            "list_zip_dir should reject `{evil_entry}` with InvalidPath, got: {list_err:?}"
        );

        let dest_root = tmp.path().join(format!("extract_{zip_name}"));
        let dest_dir = dest_root.join("inner");
        fs::create_dir_all(&dest_dir).unwrap();

        let extract_err = extract_zip_entries(&zip_path, None, &dest_dir).unwrap_err();
        assert!(
            matches!(extract_err, FsError::InvalidPath(_)),
            "extract_zip_entries should reject `{evil_entry}` with InvalidPath, got: {extract_err:?}"
        );

        assert!(
            !dest_root.join("evil.txt").exists(),
            "Zip Slip wrote evil.txt outside dest_dir for case `{evil_entry}`"
        );
        assert!(
            !tmp.path().join("evil.txt").exists(),
            "Zip Slip escaped into temp root for case `{evil_entry}`"
        );
    }
}

#[test]
fn archive_lists_nested_directories_and_extracts_cleanly() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("bundle.zip");

    // Deliberately omit an explicit `docs/` directory entry so `list_zip_dir` must synthesize it,
    // while including an explicit `assets/` directory entry to verify deduplication.
    write_test_zip(
        &zip_path,
        &[
            ("README.MD", Some(b"# ExplorerRS\n")),
            ("docs/guide.txt", Some(b"hello guide")),
            ("docs/nested/spec.json", Some(b"{\"ok\":true}")),
            ("assets/", None),
            ("assets/logo.png", Some(&[0x89, b'P', b'N', b'G'])),
        ],
    )
    .unwrap();

    let interner = ExtInterner::new();
    let root_entries = list_zip_dir(&zip_path, "", &interner).unwrap();
    let root_names: HashSet<&str> = root_entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(root_names, HashSet::from(["README.MD", "docs", "assets"]));

    let docs_dir = root_entries.iter().find(|e| e.name == "docs").unwrap();
    assert!(docs_dir.flags.is_dir());
    assert_eq!(docs_dir.ext_id, ExtId::NONE);
    assert_eq!(docs_dir.size, 0);

    let readme = root_entries.iter().find(|e| e.name == "README.MD").unwrap();
    assert!(!readme.flags.is_dir());
    assert_eq!(readme.name_fold.as_str(), "readme.md");
    assert_eq!(interner.resolve(readme.ext_id).as_deref(), Some("md"));
    assert_eq!(readme.size, 13);

    let docs_entries = list_zip_dir(&zip_path, "docs/", &interner).unwrap();
    let docs_names: HashSet<&str> = docs_entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(docs_names, HashSet::from(["guide.txt", "nested"]));

    let nested_dir = docs_entries.iter().find(|e| e.name == "nested").unwrap();
    assert!(nested_dir.flags.is_dir());

    let guide = docs_entries.iter().find(|e| e.name == "guide.txt").unwrap();
    assert!(!guide.flags.is_dir());
    assert_eq!(interner.resolve(guide.ext_id).as_deref(), Some("txt"));
    assert_eq!(guide.size, 11);

    // Full extraction preserves exact bytes and directory structure.
    let full_dest = tmp.path().join("full_out");
    let full_count = extract_zip_entries(&zip_path, None, &full_dest).unwrap();
    assert_eq!(full_count, 4);
    assert_eq!(
        fs::read(full_dest.join("README.MD")).unwrap(),
        b"# ExplorerRS\n"
    );
    assert_eq!(
        fs::read(full_dest.join("docs").join("guide.txt")).unwrap(),
        b"hello guide"
    );
    assert_eq!(
        fs::read(full_dest.join("docs").join("nested").join("spec.json")).unwrap(),
        b"{\"ok\":true}"
    );
    assert_eq!(
        fs::read(full_dest.join("assets").join("logo.png")).unwrap(),
        &[0x89, b'P', b'N', b'G']
    );

    // Selective extraction extracts only matching entries (file and directory-prefix selectors).
    let partial_dest = tmp.path().join("partial_out");
    let partial_count =
        extract_zip_entries(&zip_path, Some(&["docs/guide.txt"]), &partial_dest).unwrap();
    assert_eq!(partial_count, 1);
    assert_eq!(
        fs::read(partial_dest.join("docs").join("guide.txt")).unwrap(),
        b"hello guide"
    );
    assert!(!partial_dest.join("README.MD").exists());

    let dir_dest = tmp.path().join("dir_out");
    let dir_count = extract_zip_entries(&zip_path, Some(&["docs/"]), &dir_dest).unwrap();
    assert_eq!(dir_count, 2);
    assert_eq!(
        fs::read(dir_dest.join("docs").join("guide.txt")).unwrap(),
        b"hello guide"
    );
    assert_eq!(
        fs::read(dir_dest.join("docs").join("nested").join("spec.json")).unwrap(),
        b"{\"ok\":true}"
    );
    assert!(!dir_dest.join("README.MD").exists());
    assert!(!dir_dest.join("assets").exists());
}

#[test]
fn archive_extract_rejects_preexisting_junction_without_writing_outside() {
    let tmp = TempDir::new().unwrap();
    let outside_dir = tmp.path().join("outside");
    let dest_dir = tmp.path().join("dest");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::create_dir_all(&dest_dir).unwrap();

    let junction_dir = dest_dir.join("escape");
    create_ntfs_junction(&junction_dir, &outside_dir).unwrap();

    let zip_path = tmp.path().join("junction_traversal.zip");
    write_test_zip(
        &zip_path,
        &[
            ("escape/nested/", None),
            ("escape/nested/evil.txt", Some(b"escaped-payload")),
        ],
    )
    .unwrap();

    let err = extract_zip_entries(&zip_path, None, &dest_dir).unwrap_err();
    assert!(
        matches!(err, FsError::InvalidPath(_)),
        "expected FsError::InvalidPath when extracting through pre-existing junction, got: {err:?}"
    );

    let outside_entries: Vec<_> = fs::read_dir(&outside_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        outside_entries,
        Vec::<String>::new(),
        "zero directories or files may be created outside dest_dir via pre-existing junction"
    );

    // Also reject a file-only entry (no explicit directory record) traversing through the junction.
    let file_only_zip_path = tmp.path().join("junction_file_only.zip");
    write_test_zip(
        &file_only_zip_path,
        &[("escape/implicit_sub/evil.txt", Some(b"escaped-file-only"))],
    )
    .unwrap();
    let file_only_err = extract_zip_entries(&file_only_zip_path, None, &dest_dir).unwrap_err();
    assert!(
        matches!(file_only_err, FsError::InvalidPath(_)),
        "expected FsError::InvalidPath for file-only entry traversing junction, got: {file_only_err:?}"
    );
    let outside_entries_after: Vec<_> = fs::read_dir(&outside_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(outside_entries_after, Vec::<String>::new());

    // Also reject a file entry colliding with a pre-existing junction at the leaf path.
    let leaf_zip_path = tmp.path().join("leaf_junction.zip");
    write_test_zip(&leaf_zip_path, &[("escape", Some(b"leaf-overwrite"))]).unwrap();
    let leaf_err = extract_zip_entries(&leaf_zip_path, None, &dest_dir).unwrap_err();
    assert!(
        matches!(leaf_err, FsError::InvalidPath(_)),
        "expected FsError::InvalidPath when target file collides with pre-existing junction, got: {leaf_err:?}"
    );

    let _ = fs::remove_dir(&junction_dir);
}

#[test]
fn archive_extract_succeeds_into_dest_dir_exceeding_max_path() {
    struct ExtendedDirCleanup(PathBuf);
    impl Drop for ExtendedDirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("long_dest.zip");
    write_test_zip(
        &zip_path,
        &[
            ("root.txt", Some(b"top-level")),
            ("nested/deep/file.bin", Some(b"deep-payload")),
        ],
    )
    .unwrap();

    let seg = "d".repeat(90);
    let deep_root = tmp.path().join(&seg);
    let long_dest = deep_root.join(&seg).join(&seg).join("extract_out");
    assert!(
        long_dest.as_os_str().len() > 260,
        "test dest_dir must exceed MAX_PATH (260), got len={}",
        long_dest.as_os_str().len()
    );

    let wide_deep_root = to_extended_win32_path(&deep_root);
    let ext_deep_root = PathBuf::from(String::from_utf16_lossy(
        &wide_deep_root[..wide_deep_root.len() - 1],
    ));
    let _cleanup = ExtendedDirCleanup(ext_deep_root);

    let extracted = extract_zip_entries(&zip_path, None, &long_dest).unwrap();
    assert_eq!(extracted, 2);

    let wide_dest = to_extended_win32_path(&long_dest);
    let ext_dest = PathBuf::from(String::from_utf16_lossy(&wide_dest[..wide_dest.len() - 1]));
    assert_eq!(fs::read(ext_dest.join("root.txt")).unwrap(), b"top-level");
    assert_eq!(
        fs::read(ext_dest.join("nested").join("deep").join("file.bin")).unwrap(),
        b"deep-payload"
    );
}

#[test]
fn archive_lists_and_extracts_case_colliding_directories_case_insensitively() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("case_dirs.zip");
    write_test_zip(
        &zip_path,
        &[
            ("Docs/a.txt", Some(b"alpha")),
            ("docs/b.txt", Some(b"beta")),
            ("other/c.txt", Some(b"gamma")),
        ],
    )
    .unwrap();

    let interner = ExtInterner::new();

    // Root listing folds `Docs` and `docs` into a single `Docs` directory entry.
    let root_entries = list_zip_dir(&zip_path, "", &interner).unwrap();
    let docs_dirs: Vec<_> = root_entries
        .iter()
        .filter(|entry| entry.name_fold == "docs")
        .collect();
    assert_eq!(docs_dirs.len(), 1);
    assert_eq!(docs_dirs[0].name.as_str(), "Docs");
    assert!(docs_dirs[0].flags.is_dir());

    // Listing both "Docs" and "DOCS" returns BOTH `a.txt` and `b.txt`.
    let docs_exact = list_zip_dir(&zip_path, "Docs", &interner).unwrap();
    let exact_names: HashSet<&str> = docs_exact.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(exact_names, HashSet::from(["a.txt", "b.txt"]));

    let docs_upper = list_zip_dir(&zip_path, "DOCS", &interner).unwrap();
    let upper_names: HashSet<&str> = docs_upper.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(upper_names, HashSet::from(["a.txt", "b.txt"]));

    // Selective extraction with `"Docs/"` extracts both `a.txt` and `b.txt`, excluding `other/`.
    let dest_dir = tmp.path().join("selected_docs");
    let count = extract_zip_entries(&zip_path, Some(&["Docs/"]), &dest_dir).unwrap();
    assert_eq!(count, 2);
    assert_eq!(
        fs::read(dest_dir.join("Docs").join("a.txt")).unwrap(),
        b"alpha"
    );
    assert_eq!(
        fs::read(dest_dir.join("Docs").join("b.txt")).unwrap(),
        b"beta"
    );
    assert!(!dest_dir.join("other").exists());
}

#[test]
fn memory_credential_store_roundtrips_and_deletes_secret() {
    let store: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::new());

    assert_eq!(store.get_secret("openai").unwrap(), None);

    store.set_secret("openai", "sk-test-secret-123").unwrap();
    assert_eq!(
        store.get_secret("openai").unwrap().as_deref(),
        Some("sk-test-secret-123")
    );

    // Overwrite existing key.
    store.set_secret("openai", "sk-rotated-456").unwrap();
    assert_eq!(
        store.get_secret("openai").unwrap().as_deref(),
        Some("sk-rotated-456")
    );

    // Delete and verify absence; deleting again is idempotent.
    store.delete_secret("openai").unwrap();
    assert_eq!(store.get_secret("openai").unwrap(), None);
    store.delete_secret("openai").unwrap();

    // Empty or NUL keys are rejected.
    assert!(matches!(
        store.set_secret("", "value"),
        Err(FsError::Credential(_))
    ));
    assert!(matches!(
        store.get_secret("bad\0key"),
        Err(FsError::Credential(_))
    ));
}

#[test]
#[ignore = "mutates host Windows Credential Manager"]
fn windows_credential_store_roundtrips_and_deletes_ephemeral_secret() {
    struct Cleanup<'a>(&'a WindowsCredentialStore, &'a str);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self.0.delete_secret(self.1);
        }
    }

    let store = WindowsCredentialStore::new();
    let key = "test-ephemeral";
    let _cleanup = Cleanup(&store, key);

    let _ = store.delete_secret(key);
    assert_eq!(store.get_secret(key).unwrap(), None);

    store.set_secret(key, "ephemeral-secret-value").unwrap();
    assert_eq!(
        store.get_secret(key).unwrap().as_deref(),
        Some("ephemeral-secret-value")
    );

    store.delete_secret(key).unwrap();
    assert_eq!(store.get_secret(key).unwrap(), None);
}
