# Milestone 3: Two-Tier Hybrid Instant Search Engine Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the UAC-free two-tier hybrid search crate (`explorer-search`) — featuring a pluggable `SearchBackend` trait, structured query parser, cancellable parallel Win32 scanner, and a lazy 8 MB-capped live in-memory index synced via `ReadDirectoryChangesW` — and wire instant keystroke search into `explorer-app`.

**Architecture:** `explorer-search` defines an object-safe `SearchBackend` trait (`Arc<dyn SearchBackend>`) so a future privileged NTFS MFT/USN service plugs in cleanly in v2. For v1, `SearchCoordinator` queries `HotMemoryIndexBackend` (lazy, byte-capped compact string arena + lowercase trigram index kept fresh by `DirWatcher`) in < 20 ms whenever the target root is indexed, and falls back to `ParallelWin32Backend` (bounded `rayon` pool over `FindFirstFileExW` + `nucleo-matcher`) with instant `AtomicBool` keystroke cancellation.

**Tech Stack:** `explorer-fs`, `nucleo-matcher 0.3`, `rayon 1.12`, `parking_lot 0.13`, `crossbeam-channel 0.5`, `compact_str 0.10`, `thiserror 2`, `criterion 0.8`, `rstest 0.29`, `tempfile 3.27`.

**Spec:** [2026-12-24-explorerrs-design.md](../specs/2026-12-24-explorerrs-design.md)

## Global Constraints

- Inherits all Global Constraints from Milestones 1–2 (strict Clippy `perf`/`redundant_clone`/`unwrap_used`/`expect_used` deny, `#![deny(missing_docs)]` on `explorer-search`, `thiserror` only in library crate).
- Default search runs **without UAC / Administrator privileges**.
- `HotMemoryIndexBackend` MUST be **lazy** (zero eager indexing on cold startup) and strictly enforce its configurable RAM cap (default **8 MB**, configurable up to 15 MB) via LRU subtree eviction.
- `ParallelWin32Backend` worker threads MUST be capped at `min(available_cores, 8)`.
- Hot-index search latency target: **< 20 ms** on 100k indexed entries (`--release`); previous in-flight search MUST cancel within ~2 ms when a new keystroke arrives.
- Dynamic dispatch (`Arc<dyn SearchBackend>`) ONLY at the backend boundary; scoring & matching inner loops use static dispatch (`nucleo-matcher`).

## Review Focus

- **Reparse point / directory junction cycles (e.g., Windows `Application Data` recursive junctions):** `ParallelWin32Backend` and `HotMemoryIndexBackend` must skip reparse-point directories (`EntryFlags::REPARSE | EntryFlags::SYMLINK`) during recursive traversal so search never enters an infinite loop.
- **Malformed or adversarial search filter syntax (e.g., `size:>abc`, `ext:`, `modified:invalid`, multiple colons):** `parse_query` must degrade gracefully by treating malformed tokens as literal search text rather than panicking or returning empty results silently.
- **Stale keystroke race condition:** rapid typing (`"f"` -> `"fa"` -> `"fat"`) must cancel prior generations cleanly so results from `"f"` never overwrite or mix into `"fat"` in the UI list.
- **Hot index RAM cap enforcement under massive directory visit (200k+ files):** indexing a huge subtree must stop/evict cleanly without exceeding `max_bytes` (8 MB default) or causing OOM.
- **Turkish case-folding in search queries (`İ`/`i`, `I`/`ı`, `Ş`/`ş`, `Ğ`/`ğ`):** searching `"indir"` must match `"İndirilenler"` and `"şifre"` must match `"Şifreler.txt"`.

---

## File Structure

- Modify: `Cargo.toml` — add `crates/explorer-search` member + `nucleo-matcher`, `rayon` workspace deps.
- Create: `crates/explorer-search/Cargo.toml`, `crates/explorer-search/src/lib.rs` — library root (`#![deny(missing_docs)]`).
- Create: `crates/explorer-search/src/error.rs` — `SearchError` (`thiserror`).
- Create: `crates/explorer-search/src/query.rs` — `FileKind`, `ParsedQuery`, `parse_query(&str, now_ns: i64)`, `matches_filters(&FileEntry, &ExtInterner, &ParsedQuery)`.
- Create: `crates/explorer-search/src/backend.rs` — `SearchHit`, `SearchStats`, `SearchBackend` trait.
- Create: `crates/explorer-search/src/parallel.rs` — `ParallelWin32Backend` (bounded `rayon` pool, `FindFirstFileExW`, reparse-cycle guard, `nucleo-matcher`).
- Create: `crates/explorer-search/src/hot_index.rs` — `HotMemoryIndexBackend` (lazy indexing, compact UTF-8 arena + trigram table, hard 8 MB LRU budget, live `DirWatcher` sync).
- Create: `crates/explorer-search/src/coordinator.rs` — `SearchCoordinator` (backend routing, generation cancellation, optional v2 backend registration).
- Create: `crates/explorer-search/benches/search_bench.rs` — `criterion` benchmark for 100k indexed query latency.
- Create: `crates/explorer-search/tests/search_integration.rs` — end-to-end Win32 filesystem search tests.
- Modify: `crates/explorer-app/Cargo.toml`, `crates/explorer-app/src/toolbar.rs`, `crates/explorer-app/src/shell.rs`, `crates/explorer-app/src/file_list.rs` — live search input, scope selector pill (`Active` / `Pinned`), streaming search results view.

---

### Task 1: Structured Query Parser & Turkish-Safe Filter Matcher (`explorer-search`)

**Files:**
- Modify: `Cargo.toml`
- Create: `crates/explorer-search/Cargo.toml`
- Create: `crates/explorer-search/src/lib.rs`
- Create: `crates/explorer-search/src/error.rs`
- Create: `crates/explorer-search/src/query.rs`

**Interfaces:**
- Consumes: Milestone 1 `explorer-fs` (`FileEntry`, `ExtInterner`, `EntryFlags`).
- Produces:
  - `SearchError`
  - `FileKind::{Image, Video, Audio, Doc, Code, Archive, Folder}`
  - `ParsedQuery { pub raw_text: CompactString, pub folded_text: CompactString, pub extensions: Vec<CompactString>, pub min_size: Option<u64>, pub max_size: Option<u64>, pub modified_after_ns: Option<i64>, pub kind: Option<FileKind> }`
  - `parse_query(input: &str, now_ns: i64) -> ParsedQuery`
  - `fold_search_text(input: &str) -> CompactString` (Turkish `İ`->`i`, `I`->`i`/`ı` tolerant folding)
  - `matches_filters(entry: &FileEntry, interner: &ExtInterner, query: &ParsedQuery) -> bool`

- [ ] **Step 1: Write failing unit tests in `query.rs`**

Pin Review Focus #2 (malformed syntax) and #5 (Turkish case-folding):
- `query::parses_ext_size_modified_and_kind_filters_with_free_text`: parse `"fatura ext:pdf,docx size:>10mb modified:today kind:doc"` and verify every structured field.
- `query::treats_malformed_filter_tokens_as_literal_text`: parse `"size:>notanumber ext: report"` without error and assert `raw_text` retains `"report"` and no panic occurs.
- `query::folds_turkish_dotted_and_dotless_i_consistently`: verify `fold_search_text("İndirilenler")` contains `fold_search_text("indir")` and `fold_search_text("Şifreler")` matches `"şifre"`.
- `query::matches_filters_checks_extension_size_and_folder_kind`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-search`
Expected: FAIL (`explorer-search` crate/modules not yet created).

- [ ] **Step 3: Implement `error.rs` and `query.rs`**

Support `kb`/`mb`/`gb` size suffixes (case-insensitive), `modified:today|week|month|<YYYY>`, comma-separated `ext:`, and `kind:` mapping against static extension lookup tables. Keep `parse_query` infallible and allocation-light.

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-search
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 1**

```powershell
git add Cargo.toml Cargo.lock crates/explorer-search
git commit -m "feat(explorer-search): add structured query parser and Turkish-safe filter matcher"
```

---

### Task 2: `SearchBackend` Trait & Cancellable Parallel Win32 Scanner (`explorer-search`)

**Files:**
- Create: `crates/explorer-search/src/backend.rs`
- Create: `crates/explorer-search/src/parallel.rs`
- Create: `crates/explorer-search/tests/search_integration.rs`
- Modify: `crates/explorer-search/src/lib.rs`

**Interfaces:**
- Consumes: Task 1 (`ParsedQuery`, `SearchError`, `matches_filters`), Milestone 1 `explorer-fs` (`stream_directory`, `ExtInterner`, `EntryFlags`).
- Produces:
  - `SearchHit { pub path: PathBuf, pub name: CompactString, pub size: u64, pub modified_ns: i64, pub flags: EntryFlags, pub score: u32 }`
  - `SearchStats { pub scanned: usize, pub matched: usize, pub elapsed_ms: u64, pub cancelled: bool }`
  - `pub trait SearchBackend: Send + Sync { fn name(&self) -> &'static str; fn supports_scope(&self, root: &Path) -> bool; fn search(&self, query: &ParsedQuery, root: &Path, cancel: &AtomicBool, sink: &Sender<SearchHit>) -> Result<SearchStats, SearchError>; }`
  - `ParallelWin32Backend::new(interner: Arc<ExtInterner>, max_threads: usize) -> Result<Self, SearchError>`

- [ ] **Step 1: Write failing integration tests in `tests/search_integration.rs`**

Pin Review Focus #1 (reparse/junction cycle protection) and cancellation:
- `parallel_search::finds_nested_files_with_fuzzy_scoring_and_ext_filter`
- `parallel_search::stops_immediately_when_cancel_flag_is_set`
- `parallel_search::does_not_recurse_into_directory_symlinks_or_junctions`: create a directory symlink/junction pointing back to parent (skip gracefully if host lacks symlink privilege, or verify `should_descend(EntryFlags::DIR | EntryFlags::REPARSE) == false` directly in unit test + integration check).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-search`
Expected: FAIL (`backend` / `parallel` not defined).

- [ ] **Step 3: Implement `backend.rs` and `parallel.rs`**

Build a dedicated `rayon::ThreadPool` capped at `max_threads.clamp(1, 8)`. Traverse directories recursively using `FindFirstFileExW` (reusing `explorer-fs` primitives), explicitly skipping `EntryFlags::REPARSE | EntryFlags::SYMLINK` subdirectories to eliminate cycles. Score candidates per worker thread with thread-local `nucleo_matcher::Matcher` (zero cross-thread lock contention) and stream hits via `sink.try_send` / `send` checking `cancel.load(Ordering::Relaxed)`.

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-search
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 2**

```powershell
git add crates/explorer-search
git commit -m "feat(explorer-search): add SearchBackend trait and cancellable parallel Win32 scanner"
```

---

### Task 3: Lazy Byte-Capped Live Hot Memory Index & Coordinator (`explorer-search`)

**Files:**
- Create: `crates/explorer-search/src/hot_index.rs`
- Create: `crates/explorer-search/src/coordinator.rs`
- Create: `crates/explorer-search/benches/search_bench.rs`
- Modify: `crates/explorer-search/src/lib.rs`
- Modify: `crates/explorer-search/tests/search_integration.rs`

**Interfaces:**
- Consumes: Task 1–2 (`SearchBackend`, `ParallelWin32Backend`, `ParsedQuery`), Milestone 1 `explorer-fs` (`DirWatcher`, `WatchEvent`, `ExtInterner`).
- Produces:
  - `HotMemoryIndexBackend` (`new(interner: Arc<ExtInterner>, max_bytes: usize) -> Self` [default `8 * 1024 * 1024`], `index_root(&self, root: &Path) -> Result<usize, SearchError>`, `estimated_bytes(&self) -> usize`, `evict_lru_subtree(&self) -> bool`)
  - `SearchCoordinator` (`new(interner: Arc<ExtInterner>, index_max_bytes: usize) -> Result<Self, SearchError>`, `register_priority_backend(&self, backend: Arc<dyn SearchBackend>)`, `start_search(&self, query_str: &str, root: &Path, sink: Sender<SearchHit>) -> SearchHandle`, `notify_visited(&self, root: &Path)`)

- [ ] **Step 1: Write failing unit & integration tests**

Pin Review Focus #3 (stale keystroke cancellation) and #4 (hard 8 MB RAM cap + LRU eviction):
- `hot_index::stays_at_zero_bytes_until_first_root_indexed` (proves lazy behavior at startup).
- `hot_index::enforces_byte_budget_by_evicting_oldest_subtree`: configure a tiny 64 KB test cap, index three temp subtrees, assert `estimated_bytes() <= 65_536` and oldest root was evicted.
- `hot_index::reflects_live_file_creation_via_dir_watcher`: index a `TempDir`, create `yeni_rapor.pdf`, wait up to 500 ms, query `"yeni_rapor"`, assert hit returned.
- `coordinator::starting_new_search_cancels_previous_generation_token`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-search`
Expected: FAIL (`hot_index` / `coordinator` not defined).

- [ ] **Step 3: Implement `hot_index.rs`, `coordinator.rs`, and `benches/search_bench.rs`**

Store each indexed subtree in a compact `SubtreeIndex { root: PathBuf, last_used: Instant, string_arena: String, records: Vec<CompactRecord>, trigrams: HashMap<[u8; 3], Vec<u32>>, approx_bytes: usize }` guarded by `parking_lot::RwLock`, paired with a `DirWatcher` that applies incremental updates or `RescanRequired` refreshes. If a single subtree exceeds `max_bytes`, stop indexing it gracefully and fall back to `ParallelWin32Backend` for that root. Benchmark querying 100,000 synthetic records in `benches/search_bench.rs` and verify < 20 ms in `--release`.

- [ ] **Step 4: Run tests, lint, and `--release` benchmark**

Run:
```powershell
cargo test -p explorer-search
cargo xtask lint
cargo bench -p explorer-search --bench search_bench
```
Expected: All tests PASS; 100k indexed search < 20 ms in `--release`.

- [ ] **Step 5: Commit Task 3**

```powershell
git add crates/explorer-search
git commit -m "feat(explorer-search): add lazy byte-capped hot memory index, coordinator, and benchmarks"
```

---

### Task 4: Wire Instant Search & Scope Pill Into `explorer-app`

**Files:**
- Modify: `crates/explorer-app/Cargo.toml`
- Modify: `crates/explorer-app/src/toolbar.rs`
- Modify: `crates/explorer-app/src/shell.rs`
- Modify: `crates/explorer-app/src/file_list.rs`
- Modify: `crates/explorer-app/src/status_bar.rs`

**Interfaces:**
- Consumes: Task 3 (`SearchCoordinator`, `SearchHit`), Milestone 2 (`ExplorerWindow`, `FileListView`).
- Produces:
  - `SearchScope::{ActiveFolder, PinnedFolders}`
  - Live debounced (60 ms) keystroke search in `toolbar.rs` (`Ctrl+F` focus, `Esc` clear & restore normal directory listing), streaming ranked `SearchHit` results with parent-path column in `file_list.rs`, and status-bar index state badge (`İndeks: Güncel` / `Index: Ready`).

- [ ] **Step 1: Write failing unit tests for search generation gating in `shell.rs`**

Pin Review Focus #3 (no stale hit mixing):
- `shell_search::ignores_hits_from_superseded_search_generation`: feed mock hits tagged with generation `1` after active generation advanced to `2` and assert results remain empty.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-app shell_search`
Expected: FAIL (helper not yet defined).

- [ ] **Step 3: Implement search UI wiring across `toolbar.rs`, `shell.rs`, `file_list.rs`, and `status_bar.rs`**

Share a single `Arc<SearchCoordinator>` across all GPUI windows inside the single-instance app. On tab navigation, call `coordinator.notify_visited(&path)` so frequently used directories lazily warm the 8 MB hot index. In `file_list.rs`, show relative parent path under each search result and support double-click / "Open file location" right-click action.

- [ ] **Step 4: Run full Milestone 3 verification gate**

Run:
```powershell
cargo xtask lint
cargo xtask test
```
Expected: PASS with 0 warnings across all workspace crates.

- [ ] **Step 5: Commit Task 4**

```powershell
git add crates/explorer-app
git commit -m "feat(explorer-app): integrate live two-tier hybrid search and scope selector"
```
