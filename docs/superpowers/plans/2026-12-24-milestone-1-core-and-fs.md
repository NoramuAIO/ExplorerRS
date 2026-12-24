# Milestone 1: Workspace Foundation, Win32 FS Engine & UI-Agnostic Core Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the Cargo workspace, strict `rust-best-practices` lint/xtask harness, high-speed low-RAM Win32 filesystem library (`explorer-fs`), and UI-agnostic multi-window/i18n application core (`explorer-core`) with passing unit, integration, and `criterion` benchmark suites.

**Architecture:** `explorer-fs` encapsulates all `unsafe` Win32/COM calls (`FindFirstFileExW`, `ReadDirectoryChangesW`, `MoveFileExW`, `IFileOperation`, Windows Credential Manager) behind safe, zero-`unwrap`, `thiserror`-typed Rust APIs using `CompactString` and an interned extension table to keep 50k entries under ~6 MB. `explorer-core` consumes `explorer-fs` without any GUI dependency, managing multi-window/tab navigation state, natural sorting, atomic TOML settings, and zero-allocation compile-time `tr`/`en` localization.

**Tech Stack:** Rust 2024 edition (MSRV 1.96+, `rustc 1.100.1`), `windows 0.101`, `compact_str 0.10`, `crossbeam-channel 0.5`, `parking_lot 0.13`, `zip 9`, `thiserror 2`, `anyhow 1` (xtask only), `serde 1`, `toml 1.2`, `directories 6`, `tracing 0.1`, `rstest 0.29`, `tempfile 3.27`, `criterion 0.8`.

**Spec:** [2026-12-24-explorerrs-design.md](../specs/2026-12-24-explorerrs-design.md)

## Global Constraints

- Target platform: Windows 11 x86_64 (`build 22000+`), Rust Edition 2024, MSRV 1.96+.
- Workspace `[workspace.lints]` MUST deny `clippy::all`, `clippy::perf`, `clippy::redundant_clone`, `clippy::needless_collect`, `clippy::large_enum_variant`, `clippy::unwrap_used`, `clippy::expect_used`, and `nonstandard_style`; warn `unsafe_code` and `clippy::pedantic`.
- Every library crate (`explorer-fs`, `explorer-core`) MUST enable `#![deny(missing_docs)]` and use `thiserror` exclusively (no `anyhow` in library crates).
- Zero `unwrap()` / `expect()` / `panic!` in non-test production code; every `unsafe` block MUST carry `#[expect(unsafe_code, reason = "...")]` and a `// SAFETY:` invariant comment.
- Standard folder (< 1,000 items) read completes in < 16 ms; 50,000-item folder delivers first 256-entry chunk in < 50 ms (`--release`).
- Cloud-only OneDrive placeholders (`FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` / `FILE_ATTRIBUTE_OFFLINE`) MUST be tagged `EntryFlags::CLOUD_PLACEHOLDER` without hydrating file data.
- API keys MUST NEVER be serialized into `settings.toml` (stored exclusively in Windows Credential Manager under `ExplorerRS/`).
- PowerShell 5.1 shell environment: run sequential commands with `;` and check `$LASTEXITCODE` (never bash `&&`).

## Review Focus

- **Paths longer than 260 characters (`MAX_PATH`) and UNC network shares (`\\server\share`):** `to_extended_win32_path` must emit `\\?\` for local paths and `\\?\UNC\server\share` for UNC paths so deep directories and mapped shares never fail with `ERROR_PATH_NOT_FOUND`.
- **Zip Slip path traversal in `.zip` archives:** malicious archive entries containing `../`, leading `/`, or Windows drive prefixes (`C:\`) must be rejected with `FsError::InvalidPath` during both listing and extraction.
- **Same-volume atomic move collisions and locked files:** `move_same_volume_atomic` must never overwrite an existing destination (`MOVEFILE_REPLACE_EXISTING` off) and must return a structured error rather than clobbering data.
- **Directory watcher storm & buffer overflow (`ERROR_NOTIFY_ENUM_DIR`):** rapid bursts of file writes must coalesce within the 50 ms debounce window and cleanly stop on drop without deadlocking the background Win32 thread.
- **Corrupted or partial `settings.toml` writes:** `save_settings_atomic` must write to a sibling temp file and replace atomically, and `load_settings` must never panic on invalid TOML or unknown locale codes.

---

## File Structure

- Create: `.gitignore` — ignores `target/`, `*.log`, editor scratch files.
- Create: `rustfmt.toml` — standard formatting rules matching `rust-best-practices` Ch. 1.7.
- Create: `Cargo.toml` — workspace root with `[workspace.lints]` and pinned dependency versions.
- Create: `xtask/Cargo.toml`, `xtask/src/main.rs` — `cargo xtask lint|test|bench` runner.
- Create: `crates/explorer-fs/Cargo.toml`, `crates/explorer-fs/src/lib.rs` — library root with `#![deny(missing_docs)]` and public re-exports.
- Create: `crates/explorer-fs/src/error.rs` — `FsError` (`thiserror`).
- Create: `crates/explorer-fs/src/model.rs` — `Location`, `ExtId`, `ExtInterner`, `EntryFlags`, `FileEntry`, `DriveInfo`, `DriveKind`, `QuickAccessKind`.
- Create: `crates/explorer-fs/src/path.rs` — UTF-16 `\\?\` & `\\?\UNC\` conversion and canonicalization.
- Create: `crates/explorer-fs/src/reader.rs` — streaming Win32 `FindFirstFileExW` reader, drive enumeration, Known Folders.
- Create: `crates/explorer-fs/src/watcher.rs` — overlapped `ReadDirectoryChangesW` watcher with 50 ms debounce & clean shutdown.
- Create: `crates/explorer-fs/src/ops.rs` — `move_same_volume_atomic`, `move_cross_volume_safe`, STA `ShellOpWorker` (`IFileOperation`), Properties & Recycle Bin launchers.
- Create: `crates/explorer-fs/src/archive.rs` — read-only ZIP directory listing and Zip-Slip-safe streaming extraction.
- Create: `crates/explorer-fs/src/credentials.rs` — `CredentialStore` trait, `WindowsCredentialStore` (`CredWriteW`/`CredReadW`/`CredDeleteW`), `MemoryCredentialStore`.
- Create: `crates/explorer-fs/benches/dir_read.rs` — `criterion` benchmark for 1k and 50k entry folders.
- Create: `crates/explorer-fs/tests/win32_fs_integration.rs` — real Windows filesystem integration tests (`tempfile`).
- Create: `crates/explorer-core/Cargo.toml`, `crates/explorer-core/src/lib.rs` — UI-agnostic core root (`#![deny(missing_docs)]`).
- Create: `crates/explorer-core/src/error.rs` — `CoreError` (`thiserror`).
- Create: `crates/explorer-core/src/i18n.rs` — `Locale` (`Tr`/`En`), `TextKey`, `detect_system_locale`, `tr`, `format_bytes`.
- Create: `crates/explorer-core/src/settings.rs` — `AppSettings`, `ThemePreference`, `ViewMode`, `AiLanguageMode`, atomic load/save.
- Create: `crates/explorer-core/src/sort.rs` — natural numeric comparator & `sort_entries`.
- Create: `crates/explorer-core/src/state.rs` — `WindowId`, `TabId`, `RightDrawer`, `ClipboardIntent`, `TabState`, `WindowState`, `AppState`.

---

### Task 1: Workspace Scaffold, Strict Lints & `xtask` Harness

**Files:**
- Create: `.gitignore`
- Create: `rustfmt.toml`
- Create: `Cargo.toml`
- Create: `xtask/Cargo.toml`
- Create: `xtask/src/main.rs`
- Create: `crates/explorer-fs/Cargo.toml`
- Create: `crates/explorer-fs/src/lib.rs`
- Create: `crates/explorer-core/Cargo.toml`
- Create: `crates/explorer-core/src/lib.rs`

**Interfaces:**
- Consumes: none (repo bootstrap).
- Produces: Cargo workspace with `[workspace.lints]`, `.cargo/config.toml` alias `xtask = "run --package xtask --"`, `cargo xtask lint` / `test` / `bench`.

- [ ] **Step 1: Create workspace manifests, `.cargo/config.toml`, `.gitignore`, `rustfmt.toml`, and minimal documented `lib.rs` stubs**

Configure `[workspace]` with members `crates/explorer-fs`, `crates/explorer-core`, `xtask`; `edition = "2024"`, `rust-version = "1.96"`; exact `[workspace.lints]` from Spec §6; `[workspace.dependencies]` pinning verified versions (`windows = "0.101"`, `compact_str = "0.10"`, `crossbeam-channel = "0.5"`, `parking_lot = "0.13"`, `lru = "0.19"`, `zip = "9"`, `thiserror = "2"`, `anyhow = "1"`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `toml = "1.2"`, `directories = "6"`, `tracing = "0.1"`, `rstest = "0.29"`, `tempfile = "3.27"`, `criterion = "0.8"`).

- [ ] **Step 2: Implement `xtask/src/main.rs` with `lint`, `test`, and `bench` subcommands**

`lint` runs `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`. `test` runs `cargo test --workspace --all-features --locked` and `cargo test --workspace --doc --locked`. `bench` runs `cargo bench --workspace --locked`. Return non-zero exit code on any child command failure (using `anyhow::Result`).

- [ ] **Step 3: Generate `Cargo.lock` and verify `cargo xtask lint` fails cleanly when a forbidden lint is violated, then passes on clean stubs**

Run:
```powershell
cargo generate-lockfile
cargo xtask lint
cargo xtask test
```
Expected: All commands exit 0 with zero warnings.

- [ ] **Step 4: Commit workspace foundation**

```powershell
git add .gitignore rustfmt.toml .cargo/config.toml Cargo.toml Cargo.lock xtask crates/explorer-fs crates/explorer-core
git commit -m "chore: initialize ExplorerRS workspace with strict rust-best-practices lints and xtask"
```

---

### Task 2: Low-RAM Data Model, `ExtInterner` & Extended Win32 Path Helpers (`explorer-fs`)

**Files:**
- Create: `crates/explorer-fs/src/error.rs`
- Create: `crates/explorer-fs/src/model.rs`
- Create: `crates/explorer-fs/src/path.rs`
- Modify: `crates/explorer-fs/src/lib.rs`

**Interfaces:**
- Consumes: Task 1 workspace crate.
- Produces:
  - `FsError`
  - `Location::{Fs(PathBuf), ThisPc, ZipArchive { archive_path: PathBuf, inner_dir: CompactString }}`
  - `ExtId(pub u16)`, `ExtInterner::{new, intern(&self, ext: &str) -> ExtId, resolve(&self, id: ExtId) -> Option<CompactString>}`
  - `EntryFlags` (`DIR`, `HIDDEN`, `SYSTEM`, `SYMLINK`, `READONLY`, `ARCHIVE`, `REPARSE`, `CLOUD_PLACEHOLDER`, `CLOUD_PINNED`, `from_win32_attrs(u32) -> Self`, `is_dir`, `is_cloud_placeholder`)
  - `FileEntry`, `DriveInfo`, `DriveKind`, `QuickAccessKind`
  - `to_extended_win32_path(path: &Path) -> Vec<u16>`, `canonicalize_win32(path: &Path) -> Result<PathBuf, FsError>`

- [ ] **Step 1: Write failing unit tests in `model.rs` and `path.rs`**

Pin Review Focus #1 (long paths > 260 chars & UNC paths) and memory layout invariants:
```rust
#[test]
fn ext_interner_normalizes_case_and_deduplicates_ids() {
    let interner = ExtInterner::new();
    let a = interner.intern("PDF");
    let b = interner.intern("pdf");
    assert_eq!(a, b);
    assert_eq!(interner.resolve(a).as_deref(), Some("pdf"));
}

#[test]
fn entry_flags_tags_onedrive_recall_attributes_as_cloud_placeholder() {
    const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    const OFFLINE: u32 = 0x0000_1000;
    assert!(EntryFlags::from_win32_attrs(RECALL_ON_DATA_ACCESS).is_cloud_placeholder());
    assert!(EntryFlags::from_win32_attrs(OFFLINE).is_cloud_placeholder());
}

#[test]
fn file_entry_stays_compact_for_low_ram_budget() {
    assert!(std::mem::size_of::<FileEntry>() <= 96);
}

#[test]
fn extended_win32_path_formats_long_local_and_unc_paths() {
    let long_seg = "a".repeat(260);
    let local = PathBuf::from(format!(r"C:\dir\{long_seg}\file.txt"));
    let wide = to_extended_win32_path(&local);
    let decoded = String::from_utf16_lossy(&wide[..wide.len() - 1]);
    assert!(decoded.starts_with(r"\\?\C:\dir\"));

    let unc = Path::new(r"\\fileserver\share\docs");
    let wide_unc = to_extended_win32_path(unc);
    let decoded_unc = String::from_utf16_lossy(&wide_unc[..wide_unc.len() - 1]);
    assert_eq!(decoded_unc, r"\\?\UNC\fileserver\share\docs");
}
```

- [ ] **Step 2: Run unit tests to verify compilation/failure**

Run: `cargo test -p explorer-fs`
Expected: FAIL (modules/types not yet defined).

- [ ] **Step 3: Implement `error.rs`, `model.rs`, and `path.rs`**

Use `parking_lot::RwLock` inside `ExtInterner` with a `Vec<CompactString>` + `HashMap<CompactString, ExtId>` where `ExtId(0)` is reserved for no extension. Use `CompactString` for `name` and `name_fold` so ≤ 24-byte filenames allocate zero heap memory. In `to_extended_win32_path`, preserve paths already starting with `\\?\`, convert `\\server\share` to `\\?\UNC\server\share`, normalize `/` to `\`, and append trailing `0u16`. Add `#![deny(missing_docs)]` doc comments and doc tests on `ExtInterner::intern`.

- [ ] **Step 4: Run tests and lint verification**

Run:
```powershell
cargo test -p explorer-fs
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 2**

```powershell
git add crates/explorer-fs
git commit -m "feat(explorer-fs): add compact FileEntry model, ExtInterner, cloud flags, and extended Win32 paths"
```

---

### Task 3: Streaming Win32 Directory Reader, Drive Enumeration & Known Folders (`explorer-fs`)

**Files:**
- Create: `crates/explorer-fs/src/reader.rs`
- Create: `crates/explorer-fs/tests/win32_fs_integration.rs`
- Create: `crates/explorer-fs/benches/dir_read.rs`
- Modify: `crates/explorer-fs/src/lib.rs`
- Modify: `crates/explorer-fs/Cargo.toml`

**Interfaces:**
- Consumes: Task 2 (`FsError`, `FileEntry`, `ExtInterner`, `EntryFlags`, `DriveInfo`, `QuickAccessKind`, `to_extended_win32_path`).
- Produces:
  - `ReadOptions { pub first_chunk_size: usize, pub chunk_size: usize, pub include_hidden: bool, pub include_system: bool }` (`Default`: `256`, `2048`, `false`, `false`)
  - `DirChunk { pub generation: u64, pub entries: Vec<FileEntry>, pub is_final: bool }`
  - `stream_directory(dir: &Path, interner: &ExtInterner, opts: ReadOptions, generation: u64, current_gen: &AtomicU64, sink: &Sender<DirChunk>) -> Result<usize, FsError>`
  - `list_drives() -> Result<Vec<DriveInfo>, FsError>`
  - `known_quick_access_dirs() -> Vec<(QuickAccessKind, PathBuf)>`

- [ ] **Step 1: Write failing integration tests in `tests/win32_fs_integration.rs`**

Test streaming chunks (`first_chunk_size = 256` emits early chunk before final chunk on a 600-file temp dir), generation-token cancellation mid-scan returning `Err(FsError::Cancelled)`, skipping `.` and `..`, hiding hidden files unless `include_hidden = true`, `list_drives()` returning at least one `DriveKind::Fixed` drive with `total_bytes > 0`, and `known_quick_access_dirs()` returning Desktop/Downloads/Documents.

- [ ] **Step 2: Run integration test to verify it fails**

Run: `cargo test -p explorer-fs --test win32_fs_integration`
Expected: FAIL (`stream_directory` / `list_drives` not defined).

- [ ] **Step 3: Implement `reader.rs` and `benches/dir_read.rs`**

In `reader.rs`:
- Wrap Win32 `FindFirstFileExW` (`FindExInfoBasic`, `FindExSearchNameMatch`, `FIND_FIRST_EX_LARGE_FETCH`) with an RAII guard calling `FindClose` on drop (`// SAFETY:` comment documenting valid handle ownership).
- Convert `WIN32_FIND_DATAW` UTF-16 name without intermediate `OsString` allocations by decoding directly into a stack/reused `String`/`CompactString` buffer; compute `name_fold` and `ext_id` (skip extension for directories).
- Check `current_gen.load(Ordering::Relaxed) != generation` every 64 entries and return `Err(FsError::Cancelled)` immediately.
- Implement `list_drives()` via `GetLogicalDrives`, `GetDriveTypeW`, `GetDiskFreeSpaceExW`, and `GetVolumeInformationW`; `known_quick_access_dirs()` via `SHGetKnownFolderPath` (`FOLDERID_Desktop`, `FOLDERID_Downloads`, `FOLDERID_Documents`, `FOLDERID_Pictures`, `FOLDERID_Music`, `FOLDERID_Videos`) with RAII `CoTaskMemFree`.
- Add `benches/dir_read.rs` (`criterion`) measuring 1,000-file full read and 50,000-file first-chunk latency in `--release`.

- [ ] **Step 4: Run tests, lint, and `--release` benchmark verification**

Run:
```powershell
cargo test -p explorer-fs
cargo xtask lint
cargo bench -p explorer-fs --bench dir_read
```
Expected: All tests PASS; benchmark confirms 1k read < 16 ms and 50k first chunk < 50 ms on SSD.

- [ ] **Step 5: Commit Task 3**

```powershell
git add crates/explorer-fs
git commit -m "feat(explorer-fs): add streaming FindFirstFileExW reader, drive list, known folders, and benchmarks"
```

---

### Task 4: Debounced Overlapped `ReadDirectoryChangesW` Watcher (`explorer-fs`)

**Files:**
- Create: `crates/explorer-fs/src/watcher.rs`
- Modify: `crates/explorer-fs/src/lib.rs`
- Modify: `crates/explorer-fs/tests/win32_fs_integration.rs`

**Interfaces:**
- Consumes: Task 2 (`FsError`, `to_extended_win32_path`).
- Produces:
  - `WatchEvent::{Changed { root: PathBuf, rel_paths: Vec<CompactString> }, RescanRequired { root: PathBuf }}`
  - `DirWatcher::{start(root: PathBuf, debounce: Duration, sink: Sender<WatchEvent>) -> Result<Self, FsError>, stop(self)}`

- [ ] **Step 1: Write failing integration tests in `tests/win32_fs_integration.rs`**

Pin Review Focus #4 (burst coalescing & clean shutdown):
- `watcher_coalesces_rapid_burst_into_bounded_events`: create 50 files in a tight loop inside a `TempDir`, assert `WatchEvent::Changed` arrives within 500 ms with coalesced relative filenames (far fewer than 50 events).
- `watcher_stops_cleanly_within_100ms_without_blocking`: drop `DirWatcher` while idle and assert `stop()` finishes in < 100 ms.

- [ ] **Step 2: Run watcher tests to verify failure**

Run: `cargo test -p explorer-fs --test win32_fs_integration watcher_`
Expected: FAIL (`DirWatcher` not defined).

- [ ] **Step 3: Implement `watcher.rs`**

Open watched directory with `CreateFileW` (`FILE_LIST_DIRECTORY`, `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`, `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED`). Use two Win32 manual-reset events (`io_event`, `stop_event`) with `WaitForMultipleObjects` + `ReadDirectoryChangesW` (64 KB heap-allocated `Vec<u8>` buffer) so `stop()` signals `stop_event`, calls `CancelIoEx`, and joins the thread immediately. Coalesce modified relative paths in a `HashSet<CompactString>` and flush every `debounce` (default 50 ms); on `ERROR_NOTIFY_ENUM_DIR`, emit `WatchEvent::RescanRequired`.

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-fs
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 4**

```powershell
git add crates/explorer-fs
git commit -m "feat(explorer-fs): add overlapped ReadDirectoryChangesW watcher with 50ms debounce"
```

---

### Task 5: Atomic Moves, STA `IFileOperation` Worker, ZIP Reader/Extractor & Credential Manager (`explorer-fs`)

**Files:**
- Create: `crates/explorer-fs/src/ops.rs`
- Create: `crates/explorer-fs/src/archive.rs`
- Create: `crates/explorer-fs/src/credentials.rs`
- Modify: `crates/explorer-fs/src/lib.rs`
- Modify: `crates/explorer-fs/tests/win32_fs_integration.rs`

**Interfaces:**
- Consumes: Task 2 (`FsError`, `FileEntry`, `ExtInterner`, `to_extended_win32_path`).
- Produces:
  - `move_same_volume_atomic(src: &Path, dst: &Path) -> Result<(), FsError>`
  - `move_cross_volume_safe(src: &Path, dst: &Path) -> Result<(), FsError>`
  - `ShellOpKind::{Copy, Move, Recycle, DeletePermanent, Rename}`, `ShellOpWorker::{spawn() -> Result<Self, FsError>, submit(&self, op: ShellOpKind, owner_hwnd: Option<isize>) -> Result<(), FsError>}`
  - `open_properties_dialog(path: &Path, owner_hwnd: Option<isize>) -> Result<(), FsError>`, `open_system_recycle_bin() -> Result<(), FsError>`
  - `list_zip_dir(archive_path: &Path, inner_dir: &str, interner: &ExtInterner) -> Result<Vec<FileEntry>, FsError>`
  - `extract_zip_entries(archive_path: &Path, entry_names: Option<&[&str]>, dest_dir: &Path) -> Result<usize, FsError>`
  - `CredentialStore` trait, `WindowsCredentialStore`, `MemoryCredentialStore`

- [ ] **Step 1: Write failing unit & integration tests**

Pin Review Focus #2 (Zip Slip) and #3 (atomic move no-overwrite):
- `move_same_volume_atomic_renames_file_and_rejects_existing_destination`: verify moving to non-existent path succeeds; moving onto an existing file returns `Err(FsError::Win32 { .. })` / `Err(FsError::Io { .. })` and leaves both files' contents intact!
- `move_cross_volume_safe_preserves_bytes_and_rejects_existing_destination`: test copy-verify-rename-remove path and verify existing destination is never clobbered.
- `archive_rejects_zip_slip_traversal_entries`: construct a `.zip` containing `../evil.txt` and `subdir/good.txt` using `zip::ZipWriter`, assert `list_zip_dir` and `extract_zip_entries` reject `../evil.txt` with `FsError::InvalidPath` and write nothing outside `dest_dir`.
- `archive_lists_nested_directories_and_extracts_cleanly`: verify `list_zip_dir` returns synthetic directory entries and files at `inner_dir = ""` and `inner_dir = "docs/"`, and extraction matches bytes.
- `memory_credential_store_roundtrips_and_deletes_secret` + `#[ignore = "mutates host Windows Credential Manager"]` test for `WindowsCredentialStore` under `ExplorerRS/test-ephemeral`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-fs`
Expected: FAIL (modules not defined).

- [ ] **Step 3: Implement `ops.rs`, `archive.rs`, and `credentials.rs`**

- `move_same_volume_atomic`: call `MoveFileExW` with flags `MOVE_FILE_FLAGS(0)` (strictly NO `MOVEFILE_REPLACE_EXISTING` and NO `MOVEFILE_COPY_ALLOWED`).
- `move_cross_volume_safe`: check `!dst.exists()`, copy to `.explorerrs-tmp-<uuid>` sibling in `dst.parent()`, verify byte length matches source, `move_same_volume_atomic` temp -> `dst`, then remove `src`.
- `ShellOpWorker`: spawn dedicated thread calling `CoInitializeEx(None, COINIT_APARTMENTTHREADED)`, loop on `crossbeam-channel`, execute `IFileOperation` with `FOFX_SHOWELEVATIONPROMPT` (`FOF_ALLOWUNDO` on `Recycle`) and optional `SetOwnerWindow(hwnd)`, calling `CoUninitialize` via RAII guard on drop.
- `archive.rs`: validate every zip entry path via `ZipFile::enclosed_name()` (returning `FsError::InvalidPath` when `None`) and stream bytes via `std::io::copy`.
- `credentials.rs`: wrap `CredWriteW`, `CredReadW` (with RAII `CredFree`), and `CredDeleteW` under target prefix `"ExplorerRS/"` (`CRED_TYPE_GENERIC`, `CRED_PERSIST_LOCAL_MACHINE` / `CRED_PERSIST_ENTERPRISE` -> use `CRED_PERSIST_LOCAL_MACHINE`).

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-fs
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 5**

```powershell
git add crates/explorer-fs
git commit -m "feat(explorer-fs): add atomic moves, STA IFileOperation worker, safe ZIP support, and Win32 Credential Manager"
```

---

### Task 6: Localization (`tr`/`en`), Atomic Settings & Natural Sorting (`explorer-core`)

**Files:**
- Create: `crates/explorer-core/src/error.rs`
- Create: `crates/explorer-core/src/i18n.rs`
- Create: `crates/explorer-core/src/settings.rs`
- Create: `crates/explorer-core/src/sort.rs`
- Modify: `crates/explorer-core/src/lib.rs`

**Interfaces:**
- Consumes: `explorer_fs::{FileEntry, ExtInterner, FsError}`.
- Produces:
  - `CoreError`
  - `Locale::{Tr, En}`, `TextKey`, `detect_system_locale() -> Locale`, `tr(locale: Locale, key: TextKey) -> &'static str`, `format_bytes(bytes: u64, locale: Locale) -> CompactString`
  - `ThemePreference`, `ViewMode`, `AiLanguageMode`, `AppSettings`, `load_settings(&Path) -> Result<AppSettings, CoreError>`, `save_settings_atomic(&Path, &AppSettings) -> Result<(), CoreError>`
  - `SortColumn::{Name, Modified, Kind, Size}`, `SortDirection::{Ascending, Descending}`, `sort_entries(&mut [FileEntry], SortColumn, SortDirection, folders_first: bool, &ExtInterner)`

- [ ] **Step 1: Write failing unit tests across `i18n.rs`, `settings.rs`, and `sort.rs`**

Pin Review Focus #5 (settings integrity & no API key field) and bilingual/natural sort rules:
- `i18n::all_text_keys_return_non_empty_strings_for_tr_and_en`
- `i18n::format_bytes_respects_locale_decimal_separator` (`1536` -> `"1,5 KB"` in `Tr`, `"1.5 KB"` in `En`)
- `settings::defaults_enforce_spec_ram_and_journal_caps` (`thumbnail_cache_mb == 16`, `search_index_mb == 8`, `journal_retention == 20`, `ai_rename_ambiguous == true`, `ai_exclude_cloud_placeholders == true`)
- `settings::save_atomic_and_load_roundtrips_and_rejects_corrupt_toml` (never panics on garbage TOML, returns `Err(CoreError::SettingsParse(_))`; serialized TOML contains zero secret/api_key fields)
- `sort::natural_order_places_file2_before_file10_and_keeps_folders_first`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-core`
Expected: FAIL (modules not defined).

- [ ] **Step 3: Implement `error.rs`, `i18n.rs`, `settings.rs`, and `sort.rs`**

- `i18n.rs`: map `GetUserDefaultUILanguage() & 0x3FF == 0x1F` (Turkish primary lang ID `LANG_TURKISH`) to `Locale::Tr`, else `Locale::En`. Use exhaustive `match` on `(locale, key)` returning `&'static str`.
- `settings.rs`: clamp `thumbnail_cache_mb` to `4..=32` (default `16`) and `search_index_mb` to `2..=15` (default `8`) on load to match Spec §8; write to `<file>.tmp` + flush + `MoveFileExW` (`MOVEFILE_REPLACE_EXISTING` for config file atomic swap).
- `sort.rs`: zero-allocation natural string comparator operating directly on `&str` byte slices (`name_fold`) comparing numeric digit runs by length then lexicographical value.

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-core
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 6**

```powershell
git add crates/explorer-core
git commit -m "feat(explorer-core): add tr/en i18n, atomic TOML settings, and zero-alloc natural sorting"
```

---

### Task 7: Multi-Window, Multi-Tab State Machine & Commands (`explorer-core`)

**Files:**
- Create: `crates/explorer-core/src/state.rs`
- Modify: `crates/explorer-core/src/lib.rs`

**Interfaces:**
- Consumes: Task 6 (`CoreError`, `AppSettings`, `SortColumn`, `SortDirection`, `ViewMode`), `explorer_fs::Location`.
- Produces:
  - `WindowId(pub u64)`, `TabId(pub u64)`, `RightDrawer::{Closed, Preview, AiOrganizer}`, `ClipboardOp::{Copy, Cut}`, `ClipboardIntent { pub op: ClipboardOp, pub paths: Vec<PathBuf> }`
  - `TabState` (`navigate`, `go_back`, `go_forward`, `go_up`, `next_generation`)
  - `WindowState` (`open_tab`, `close_tab`, `activate_tab`, `active_tab`, `active_tab_mut`, `toggle_drawer`)
  - `AppState` (`new(AppSettings)`, `open_window(Location) -> WindowId`, `close_window(WindowId)`, `open_tab_in_active_window(Location) -> Result<TabId, CoreError>`, `set_clipboard`, `clipboard`)

- [ ] **Step 1: Write failing unit tests in `state.rs`**

Test each behavior in its own test function:
- `tab::navigate_pushes_back_history_clears_forward_and_bumps_generation`
- `tab::go_back_and_go_forward_restore_locations_without_losing_stack`
- `tab::go_up_from_drive_root_transitions_to_this_pc` (`C:\` -> `Location::ThisPc`)
- `tab::go_up_from_zip_root_transitions_to_parent_fs_directory` (`archive.zip / ""` -> parent folder of `archive.zip`)
- `window::closing_last_tab_signals_window_close_and_keeps_active_index_valid`
- `window::toggle_drawer_switches_between_preview_ai_and_closed`
- `app::multi_window_open_tab_targets_focused_window_and_shares_clipboard`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-core state`
Expected: FAIL (`state` module not defined).

- [ ] **Step 3: Implement `state.rs`**

Use monotonic `u64` counters for `WindowId`, `TabId`, and per-tab `generation`. Keep `back_stack` bounded at 64 entries (`VecDeque` or ring-cap) to prevent unbounded memory growth during long sessions.

- [ ] **Step 4: Run full Milestone 1 verification gate**

Run:
```powershell
cargo xtask lint
cargo xtask test
```
Expected: All workspace unit tests, integration tests, doc tests, and strict Clippy lints PASS with 0 warnings.

- [ ] **Step 5: Commit Task 7**

```powershell
git add crates/explorer-core
git commit -m "feat(explorer-core): add multi-window, multi-tab navigation state machine and clipboard model"
```
