//! Integration tests for Win32 directory streaming, drive enumeration, and known folders.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use crossbeam_channel::{bounded, unbounded};
use explorer_fs::{
    DirChunk, DriveKind, EntryFlags, ExtId, ExtInterner, FsError, QuickAccessKind, ReadOptions,
    known_quick_access_dirs, list_drives, stream_directory, to_extended_win32_path,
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
