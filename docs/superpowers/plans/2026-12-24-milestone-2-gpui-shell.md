# Milestone 2: Modern Windows 11 GPUI Shell & Isolated Shell Context Menu Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Deliver a usable, 120 FPS modern Windows 11 File Explorer desktop app (`explorer-app`) built on GPUI (`gpui-kit`) with Mica Alt, single-instance multi-window IPC, virtualized file views, bounded 16 MB thumbnail / 4 MB icon caches, drag-and-drop, inline rename, Preview drawer, and an isolated zero-resident-RAM Windows shell context menu helper (`explorer-shell-helper`).

**Architecture:** `explorer-app` renders the familiar Windows 11 Explorer layout purely in Rust using `gpui-kit` 1.1 (`gpui` 0.3 + DirectX 11 + DirectWrite) while delegating all filesystem/state logic to Milestone 1's `explorer-fs` and `explorer-core`. An early Milestone 2 RAM gate measures real Windows 11 `Private Working Set` before building all panels. Third-party shell extensions (`IContextMenu`) execute in a disposable child binary (`explorer-shell-helper.exe`) so extension DLLs never bloat main-process RAM or crash the app.

**Tech Stack:** `gpui-kit 1.1` (`gpui 0.3`, `gpui_platform 0.3`, `gpui-component 1.1`), `raw-window-handle 0.6`, `windows 0.101` (DWM, Shell, OLE DragDrop, Named Pipes, Process Memory), `lru 0.19`, `tokio 1.55`, `anyhow 1`, `tracing-subscriber 0.3`, `explorer-fs`, `explorer-core`.

**Spec:** [2026-12-24-explorerrs-design.md](../specs/2026-12-24-explorerrs-design.md)

## Global Constraints

- Inherits all Global Constraints from Milestone 1 (Edition 2024, MSRV 1.96+, strict Clippy `unwrap_used`/`expect_used`/`perf`/`redundant_clone` deny, `#![deny(missing_docs)]` on library crates, `// SAFETY:` on all `unsafe` blocks).
- Idle `Private Working Set` (single window, normal folder open, thumbnail grid closed) target: **≤ 45 MB** — verified via an explicit `--release` measurement gate in Task 3 before building the remaining panels.
- Icon cache hard cap: **≤ 4 MB**; Thumbnail LRU cache hard cap: **16 MB default** (configurable up to 32 MB), populated lazily only when Large Icons / Preview is active.
- Cloud-only OneDrive placeholders (`EntryFlags::CLOUD_PLACEHOLDER`) MUST NEVER be hydrated by thumbnails (`SIIGBF_INCACHEONLY` only) or Preview pane.
- Third-party `IContextMenu` shell extensions MUST run strictly inside `explorer-shell-helper.exe`, never loaded into `explorer-app.exe`.
- Single-instance multi-window via per-user SID Named Mutex + Named Pipe; launching `explorer-rs.exe <path>` opens a new tab by default (`--new-window` opens a new window).
- All user-visible strings MUST come from `explorer_core::i18n::tr(locale, key)` (`tr` + `en`).

## Review Focus

- **Cloud-only OneDrive file clicked in Preview or scrolled in Large Icons:** must display a cloud placeholder badge / cached thumbnail only and NEVER trigger OS download hydration.
- **Third-party shell extension crash or hang in `Shift+RightClick`:** because `IContextMenu` runs inside `explorer-shell-helper.exe`, a faulting shell DLL must terminate only the helper while `explorer-app` remains responsive with zero leaked RAM.
- **Second launch CLI forwarding with Unicode/Turkish paths and spaces:** `explorer-rs.exe "C:\Users\İsim\Yeni Klasör"` must serialize cleanly over the Named Pipe (length-prefixed UTF-8 JSON) and focus the active window without mangling characters.
- **High-DPI multi-monitor move & system theme switch (`AppsUseLightTheme`):** DWM dark-mode attribute and GPUI Fluent theme palette must update cleanly without text blurriness or flicker.
- **Inline `F2` rename with invalid Windows characters (`<>:"/\|?*`) or reserved names (`CON`, `NUL`):** must show an inline localized validation error before touching Win32 filesystem APIs and auto-select only the filename stem (excluding extension).

---

## File Structure

- Modify: `Cargo.toml` — add `crates/explorer-shell-helper` and `crates/explorer-app` workspace members + `gpui-kit`, `raw-window-handle`, `tracing-subscriber`, `tokio` deps.
- Create: `crates/explorer-fs/src/icons.rs` — bounded 4 MB icon cache (`SHGetFileInfoW`) & 16 MB LRU thumbnail cache (`IShellItemImageFactory`, `SIIGBF_INCACHEONLY` for cloud placeholders).
- Create: `crates/explorer-fs/src/drag_drop.rs` — OLE `IDropTarget` + `DoDragDrop` (`CF_HDROP`) bridge.
- Create: `crates/explorer-shell-helper/Cargo.toml`, `crates/explorer-shell-helper/src/main.rs` — isolated classic `IContextMenu`/`IContextMenu2`/`IContextMenu3` popup host.
- Create: `crates/explorer-app/Cargo.toml`, `crates/explorer-app/src/main.rs` — entrypoint, logging, IPC bootstrap, GPUI app startup.
- Create: `crates/explorer-app/src/ipc.rs` — Named Mutex + Named Pipe single-instance coordinator (`IpcCommand`).
- Create: `crates/explorer-app/src/win32_chrome.rs` — `HWND` extraction, DWM Mica Alt (`DWMSBT_TABBEDWINDOW`), dark mode attribute, `query_private_working_set_bytes()`.
- Create: `crates/explorer-app/src/theme.rs` — Windows 11 Fluent Light/Dark theme tokens & system theme detection.
- Create: `crates/explorer-app/src/shell.rs` — main GPUI `ExplorerWindow` view wiring `AppState`, async FS streaming, and `DirWatcher`.
- Create: `crates/explorer-app/src/titlebar.rs` — custom Mica tab bar + window controls.
- Create: `crates/explorer-app/src/toolbar.rs` — Back/Forward/Up/Refresh, Breadcrumb/editable path input, Search slot (wired in Milestone 3), Command bar, AI/Preview toggles.
- Create: `crates/explorer-app/src/sidebar.rs` — Quick Access, This PC drives with usage bars, Pinned UNC shares, Recycle Bin shortcut.
- Create: `crates/explorer-app/src/file_list.rs` — 120 FPS virtualized Details/List/Large Icons view, selection, inline `F2` rename, GPUI context menu + `explorer-shell-helper` launcher.
- Create: `crates/explorer-app/src/preview_drawer.rs` — streaming 64 KB text/code preview, bounded image preview, folder/PDF/ZIP summary card.
- Create: `crates/explorer-app/src/status_bar.rs` — item count, selection stats, view switcher, live RAM readout.

---

### Task 1: Bounded Icon & Cloud-Safe Thumbnail Cache (`explorer-fs`)

**Files:**
- Create: `crates/explorer-fs/src/icons.rs`
- Modify: `crates/explorer-fs/src/lib.rs`
- Modify: `crates/explorer-fs/Cargo.toml`

**Interfaces:**
- Consumes: Milestone 1 `explorer-fs` (`ExtId`, `EntryFlags`, `FsError`, `to_extended_win32_path`).
- Produces:
  - `RgbaImage { pub width: u32, pub height: u32, pub pixels: Arc<[u8]> }` (`byte_len(&self) -> usize`)
  - `IconCache` (`new(max_bytes: usize) -> Self` [default `4 * 1024 * 1024`], `get_or_load_ext(&self, ext_id: ExtId, ext: &str, is_dir: bool) -> Result<RgbaImage, FsError>`, `current_bytes(&self) -> usize`)
  - `ThumbnailCache` (`new(max_bytes: usize) -> Self` [default `16 * 1024 * 1024`], `get_or_load(&self, path: &Path, flags: EntryFlags, edge_px: u32) -> Result<Option<RgbaImage>, FsError>`, `evict_to_budget(&self)`, `current_bytes(&self) -> usize`)

- [ ] **Step 1: Write failing unit & integration tests in `icons.rs`**

Pin Review Focus #1 (cloud placeholder safety) and hard byte-budget eviction:
- `thumbnail_cache::evicts_lru_entries_when_byte_budget_exceeded`: insert synthetic `RgbaImage` entries exceeding a 1 MB test budget and assert `current_bytes() <= 1_048_576` and oldest entry is evicted.
- `thumbnail_cache::selects_incacheonly_flag_for_cloud_placeholders`: verify helper `thumbnail_flags_for(EntryFlags::CLOUD_PLACEHOLDER)` includes `SIIGBF_INCACHEONLY` and never requests network hydration; verify normal local files use `SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK`.
- `icon_cache::loads_windows_directory_and_txt_icons_within_budget`: real Win32 test verifying non-empty RGBA bitmap returned for directory and `.txt`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-fs icons`
Expected: FAIL (`icons` module not defined).

- [ ] **Step 3: Implement `icons.rs`**

Use `SHGetFileInfoW` (`SHGFI_ICON | SHGFI_USEFILEATTRIBUTES`) converted from `HICON` -> 32-bit premultiplied BGRA/RGBA via `GetIconInfo` + `GetDIBits` (releasing `HICON`/`HBITMAP` with RAII guards). Use `SHCreateItemFromParsingName` -> `IShellItemImageFactory::GetImage` for thumbnails; track exact `current_bytes` alongside `lru::LruCache` and pop least-recently-used entries whenever `current_bytes + incoming > max_bytes`.

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-fs
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 1**

```powershell
git add crates/explorer-fs
git commit -m "feat(explorer-fs): add byte-bounded icon and cloud-safe LRU thumbnail caches"
```

---

### Task 2: Isolated Windows Shell Context Menu Binary (`explorer-shell-helper`)

**Files:**
- Create: `crates/explorer-shell-helper/Cargo.toml`
- Create: `crates/explorer-shell-helper/src/main.rs`
- Modify: `Cargo.toml`

**Interfaces:**
- Consumes: `windows 0.101`, `serde`/`serde_json` (for stdin payload).
- Produces:
  - Standalone tiny Windows binary `explorer-shell-helper.exe` accepting JSON on stdin: `{ "owner_hwnd": isize, "screen_x": i32, "screen_y": i32, "paths": Vec<PathBuf> }`.
  - Helper parser `parse_request(json: &str) -> anyhow::Result<ShellMenuRequest>` and `validate_paths_share_parent(&[PathBuf]) -> anyhow::Result<PathBuf>`.

- [ ] **Step 1: Write failing unit tests in `crates/explorer-shell-helper/src/main.rs`**

Pin Review Focus #2 (isolation contract & input validation):
- `request_parser::deserializes_turkish_unicode_paths_from_json`
- `request_parser::rejects_empty_path_list`
- `request_parser::groups_sibling_paths_under_common_parent_directory`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-shell-helper`
Expected: FAIL (crate/functions not yet implemented).

- [ ] **Step 3: Implement `explorer-shell-helper`**

Initialize STA COM (`OleInitialize`), create a hidden message-only helper window (`HWND_MESSAGE`) to forward `WM_INITMENUPOPUP`, `WM_DRAWITEM`, `WM_MEASUREITEM`, and `WM_MENUCHAR` to `IContextMenu2` / `IContextMenu3` (required by 7-Zip, Git, and owner-drawn shell menus), resolve parent `IShellFolder` + child relative PIDLs via `SHParseDisplayName` / `ILFindLastID`, call `QueryContextMenu`, display via `TrackPopupMenuEx` at `(screen_x, screen_y)`, invoke selected command via `InvokeCommand` (`CMINVOKECOMMANDINFOEX`), release COM objects, and exit process cleanly with code 0.

- [ ] **Step 4: Run tests, build release binary, and lint**

Run:
```powershell
cargo test -p explorer-shell-helper
cargo build --release -p explorer-shell-helper
cargo xtask lint
```
Expected: PASS; `target/release/explorer-shell-helper.exe` builds cleanly.

- [ ] **Step 5: Commit Task 2**

```powershell
git add Cargo.toml Cargo.lock crates/explorer-shell-helper
git commit -m "feat(explorer-shell-helper): add isolated out-of-process Win32 IContextMenu helper binary"
```

---

### Task 3: Single-Instance Named Pipe IPC, Win11 Mica Chrome & Early 45 MB RAM Gate (`explorer-app`)

**Files:**
- Create: `crates/explorer-app/Cargo.toml`
- Create: `crates/explorer-app/src/ipc.rs`
- Create: `crates/explorer-app/src/win32_chrome.rs`
- Create: `crates/explorer-app/src/theme.rs`
- Create: `crates/explorer-app/src/main.rs`
- Modify: `Cargo.toml`

**Interfaces:**
- Consumes: Milestone 1 `explorer-core` (`AppState`, `AppSettings`, `Locale`), `gpui-kit 1.1`, `raw-window-handle 0.6`, `windows 0.101`.
- Produces:
  - `IpcCommand::{OpenTab { path: Option<PathBuf> }, OpenWindow { path: Option<PathBuf> }}`
  - `InstanceRole::{Primary(IpcServer), Secondary}`
  - `acquire_or_forward(pipe_name: &str, cmd: &IpcCommand) -> anyhow::Result<InstanceRole>`
  - `apply_mica_alt(hwnd: isize, dark_mode: bool) -> anyhow::Result<()>`
  - `detect_system_dark_mode() -> bool`
  - `query_private_working_set_bytes() -> anyhow::Result<u64>`
  - `FluentTheme` (`dark()`, `light()`, `for_preference(ThemePreference)`)

- [ ] **Step 1: Write failing unit & integration tests in `ipc.rs` and `win32_chrome.rs`**

Pin Review Focus #3 (Unicode Named Pipe forwarding), #4 (system theme toggle), and RAM measurement utility:
- `ipc::secondary_forwards_turkish_unicode_path_to_primary_server`: start `IpcServer` on a test-unique pipe name `\\.\pipe\ExplorerRS-Test-<uuid>`, call `send_command` with `OpenTab { path: Some(PathBuf::from(r"C:\Users\İsim\Yeni Klasör")) }`, assert primary channel receives exact `IpcCommand` within 250 ms.
- `theme::resolves_palette_and_dwm_dark_flag_on_system_theme_toggle`: verify `FluentTheme::resolve(ThemePreference::System, true)` switches cleanly to dark palette + `dwm_dark == true`, and `FluentTheme::resolve(ThemePreference::System, false)` switches to light palette + `dwm_dark == false`.
- `win32_chrome::query_private_working_set_returns_positive_bytes`: verify `GetProcessMemoryInfo` succeeds and returns `> 0`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-app`
Expected: FAIL (`explorer-app` not yet created).

- [ ] **Step 3: Implement `ipc.rs`, `win32_chrome.rs`, `theme.rs`, and minimal GPUI + Mica `main.rs` shell**

- Disable unused `gpui-kit` default features (`default-features = false`, enable only `gpui-pre`, `component`, minimal needed assets — NO `x11` or `web-threads`!).
- Implement `ipc.rs` with Named Mutex (`CreateMutexW`) + length-prefixed UTF-8 JSON frames over Win32 Named Pipe (`CreateNamedPipeW` / `CreateFileW`).
- In `win32_chrome.rs`, apply `DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_TABBEDWINDOW (4)` and `DWMWA_USE_IMMERSIVE_DARK_MODE (20)` via `DwmSetWindowAttribute` using `raw_window_handle::HasWindowHandle`, gracefully ignoring unsupported OS errors.
- Add `--measure-idle-ram` CLI diagnostic flag to `main.rs` that opens the minimal GPUI + Mica window, waits 1 second after first paint, logs `Private Working Set` in MB, and exits 0.

- [ ] **Step 4: Run tests, lint, and execute the Milestone 2 RAM Verification Gate (`--release`)**

Run:
```powershell
cargo test -p explorer-app
cargo xtask lint
cargo run --release -p explorer-app -- --measure-idle-ram
```
Expected: All tests PASS; `--measure-idle-ram` prints measured working set. If baseline exceeds 45 MB, profile/trim `gpui-kit` features or font/asset bundles and record the exact baseline before proceeding to Task 4.

- [ ] **Step 5: Commit Task 3**

```powershell
git add Cargo.toml Cargo.lock crates/explorer-app
git commit -m "feat(explorer-app): add single-instance IPC, Win11 Mica Alt chrome, Fluent theme, and RAM gate"
```

---

### Task 4: Explorer Shell Chrome — Tabs, Breadcrumb Toolbar, Sidebar & Status Bar (`explorer-app`)

**Files:**
- Create: `crates/explorer-app/src/shell.rs`
- Create: `crates/explorer-app/src/titlebar.rs`
- Create: `crates/explorer-app/src/toolbar.rs`
- Create: `crates/explorer-app/src/sidebar.rs`
- Create: `crates/explorer-app/src/status_bar.rs`
- Modify: `crates/explorer-app/src/main.rs`

**Interfaces:**
- Consumes: Task 3 (`FluentTheme`, `win32_chrome`, `ipc`), Milestone 1 (`AppState`, `Location`, `stream_directory`, `list_drives`, `known_quick_access_dirs`, `DirWatcher`, `tr`, `format_bytes`).
- Produces:
  - `ExplorerWindow` GPUI root view owning `WindowId`, active tab entries (`Arc<Vec<FileEntry>>`), `ExtInterner`, `DirWatcher`, and background task bridge.
  - Pure breadcrumb splitter `breadcrumb_segments(loc: &Location, locale: Locale) -> Vec<BreadcrumbSegment>` (unit testable).
  - Pure path-input parser `parse_address_input(raw: &str) -> Location` (handles `C:\...`, `\\server\share`, `.zip`, `"This PC"`/`"Bu Bilgisayar"`).

- [ ] **Step 1: Write failing unit tests for breadcrumb & address-bar parsing in `toolbar.rs`**

- `toolbar::breadcrumb_segments_splits_nested_win32_and_zip_paths`
- `toolbar::parse_address_input_handles_unc_local_zip_and_localized_this_pc`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-app toolbar`
Expected: FAIL (`toolbar` not defined).

- [ ] **Step 3: Implement `titlebar.rs`, `toolbar.rs`, `sidebar.rs`, `status_bar.rs`, and `shell.rs`**

- `titlebar.rs`: custom frameless Mica tab strip with `[+]` new tab button, active tab pill, close buttons, and native min/max/close controls; handles `Ctrl+T`, `Ctrl+W`, `Ctrl+Tab`, `Ctrl+N`.
- `toolbar.rs`: Back/Forward/Up/Refresh buttons, interactive clickable Breadcrumb bar that switches to editable path input on click or `Ctrl+L`/`Alt+D`, placeholder Search input (connected in Milestone 3), compact Command bar (`New`, `Cut`, `Copy`, `Paste`, `Rename`, `Delete`, `Sort`, `View`), and right-side `AI Organizer` + `Preview` drawer toggles.
- `sidebar.rs`: Quick Access (`known_quick_access_dirs`), `This PC` drives with visual capacity bars (`free_bytes / total_bytes`), Pinned UNC shares (`AppSettings.pinned_unc_shares`), and `Recycle Bin ↗` button calling `open_system_recycle_bin()`.
- `shell.rs`: subscribes to IPC events, streams `DirChunk` batches onto the GPUI foreground executor, manages `DirWatcher` lifecycle per active tab, and refreshes theme on system theme change.

- [ ] **Step 4: Run tests, lint, and manual smoke-launch**

Run:
```powershell
cargo test -p explorer-app
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 4**

```powershell
git add crates/explorer-app
git commit -m "feat(explorer-app): implement Mica tab bar, breadcrumb toolbar, sidebar, and status bar"
```

---

### Task 5: 120 FPS Virtualized File Views, Inline `F2` Rename, Context Menus & Drag-Drop (`explorer-fs` + `explorer-app`)

**Files:**
- Create: `crates/explorer-fs/src/drag_drop.rs`
- Modify: `crates/explorer-fs/src/lib.rs`
- Create: `crates/explorer-app/src/file_list.rs`
- Modify: `crates/explorer-app/src/shell.rs`

**Interfaces:**
- Consumes: Task 1 (`IconCache`, `ThumbnailCache`), Task 2 (`explorer-shell-helper`), Task 4 (`ExplorerWindow`), Milestone 1 (`ShellOpWorker`, `sort_entries`, `open_properties_dialog`).
- Produces:
  - `validate_windows_filename(name: &str) -> Result<(), FilenameValidationError>` (rejects empty, `<>:"/\|?*`, trailing space/dot, Windows reserved device names `CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`).
  - `filename_stem_selection_range(name: &str, is_dir: bool) -> Range<usize>` (for `F2` stem selection).
  - `OleDragDropBridge` (`register_drop_target(hwnd, sink)`, `start_file_drag(paths: &[PathBuf]) -> Result<DropEffect, FsError>`).
  - `FileListView` GPUI component supporting `ViewMode::{Details, List, LargeIcons}` with GPUI `uniform_list` virtualization.

- [ ] **Step 1: Write failing unit tests in `file_list.rs`**

Pin Review Focus #2 (isolated helper crash resilience) and #5 (Windows filename validation & `F2` stem selection):
- `rename::rejects_invalid_win32_chars_and_reserved_device_names` (`"a:b.txt"`, `"CON.txt"`, `"nul"`, `"file."`, `"   "` all return `Err`).
- `rename::selects_stem_before_last_dot_for_files_and_full_name_for_dirs` (`"archive.tar.gz"` -> `0..11`, `".gitignore"` -> `0..10`, dir `"v1.0"` -> `0..4`).
- `shell_menu::handles_helper_nonzero_exit_without_panicking`: verify helper runner maps a failing/crashing child exit code to a logged non-fatal error while leaving window state untouched.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-app file_list`
Expected: FAIL (`file_list` not defined).

- [ ] **Step 3: Implement `drag_drop.rs` and `file_list.rs`**

- `file_list.rs`: render only visible viewport rows/grid rows via GPUI `uniform_list`; lazily request icons/thumbnails for visible indices using current `generation`; wire `Ctrl+A`, `Shift+Click`, `Ctrl+Click`, double-click (`ShellExecuteW` open or navigate into dir/`.zip`), `Ctrl+Shift+N` (new folder + immediate `F2` rename), `F2` inline rename with `validate_windows_filename`, `Ctrl+Z` (undo last inline rename/move), `Del`/`Shift+Del`/`Ctrl+C/X/V` via `ShellOpWorker`, `Alt+Enter` properties.
- Context menus: normal right-click opens modern GPUI menu (Open, Cut/Copy/Paste, Rename, Delete, Open in Terminal [`wt.exe` fallback `powershell.exe`], Open in VS Code [if on PATH/LocalAppData], ✨ AI Organize, Properties, and `"Windows Shell Menu (Shift+Right Click)"`); `Shift+RightClick` or clicking that item spawns `explorer-shell-helper.exe` with JSON on stdin.
- `drag_drop.rs`: implement `IDropTarget` (`CF_HDROP` accept/highlight/drop to `ShellOpWorker`) and `DoDragDrop` outbound `IDataObject` (`CF_HDROP`).

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test --workspace
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 5**

```powershell
git add crates/explorer-fs crates/explorer-app
git commit -m "feat(explorer-app): add virtualized file views, inline F2 rename, context menus, and OLE drag-drop"
```

---

### Task 6: Cloud-Safe Preview Drawer & Full Milestone 2 Verification (`explorer-app`)

**Files:**
- Create: `crates/explorer-app/src/preview_drawer.rs`
- Modify: `crates/explorer-app/src/shell.rs`

**Interfaces:**
- Consumes: Task 1 (`ThumbnailCache`), Task 5 (`FileListView` selection), Milestone 1 (`FileEntry`, `EntryFlags`, `list_zip_dir`, `tr`, `format_bytes`).
- Produces:
  - `PreviewPayload::{Empty, CloudPlaceholder { name, size }, Text { content: String, truncated: bool }, Image(RgbaImage), SummaryCard { kind, size, details: Vec<(TextKey, CompactString)> }}`
  - `load_preview(path: &Path, entry: &FileEntry, max_text_bytes: usize) -> PreviewPayload` (default `65_536` bytes; strictly returns `PreviewPayload::CloudPlaceholder` without opening file when `entry.flags.is_cloud_placeholder()`).
  - `PreviewDrawer` GPUI component toggled via `Alt+P` or toolbar button.

- [ ] **Step 1: Write failing unit tests in `preview_drawer.rs`**

Pin Review Focus #1 (cloud placeholder never opened) and 64 KB truncation:
- `preview::returns_cloud_placeholder_without_reading_disk`: construct a `FileEntry` with `EntryFlags::CLOUD_PLACEHOLDER` pointing to a real file (or unreadable sentinel path) and assert `load_preview` returns `PreviewPayload::CloudPlaceholder` immediately.
- `preview::truncates_large_utf8_text_at_64kb_boundary`: write a 100 KB UTF-8 file in `TempDir`, assert `load_preview` returns `PreviewPayload::Text { truncated: true, .. }` with `content.len() <= 65_536` and valid UTF-8 char boundary.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-app preview_drawer`
Expected: FAIL (`preview_drawer` not defined).

- [ ] **Step 3: Implement `preview_drawer.rs` and wire into `shell.rs`**

Load previews asynchronously on a bounded background worker keyed by selection generation so fast arrow-key scrolling never queues stale file reads; render clean Fluent preview cards in `PreviewDrawer`.

- [ ] **Step 4: Run full Milestone 2 verification + `--release` idle RAM check**

Run:
```powershell
cargo xtask lint
cargo xtask test
cargo run --release -p explorer-app -- --measure-idle-ram
```
Expected: All tests and lints PASS with 0 warnings; idle RAM stays within ≤ 45 MB budget.

- [ ] **Step 5: Commit Task 6**

```powershell
git add crates/explorer-app
git commit -m "feat(explorer-app): add cloud-safe streaming preview drawer and complete Milestone 2"
```
