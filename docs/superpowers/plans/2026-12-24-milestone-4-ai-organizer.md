# Milestone 4: Flagship AI Organizer & WAL Undo Engine Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the flagship **AI Organizer** engine (`explorer-ai`) — tiered local scanner, deterministic system/project/OneDrive guards, bounded 4 KB local extractors, cloud PII redactor, provider-agnostic LLM adapters (OpenAI/Ollama/LM Studio, Gemini, Claude), Type-State plan validator (`Draft → Validated → Approved`), crash-safe persistent JSONL WAL journal with 1-click Undo — and its interactive GPUI approval drawer in `explorer-app`.

**Architecture:** `explorer-ai` separates local scanning, provider communication, deterministic validation, and transactional execution into strict stages. Compile-time Type-State (`OrganizationPlan<Draft>` → `Validated` → `Approved`) guarantees unvalidated or unapproved plans cannot even compile a call to `.execute()`. Cloud providers pass through a mandatory 2-step privacy/token gate and deterministic `PiiRedactor`. Every approved move/rename writes intent + commit entries (`sync_data`) to `%LOCALAPPDATA%\ExplorerRS\journals\<uuid>.jsonl` so 1-click Undo and crash recovery work reliably across restarts.

**Tech Stack:** `explorer-fs`, `explorer-core`, `tokio 1.55`, `reqwest 0.13` (`rustls`, `json`, `stream`), `serde 1`, `serde_json 1`, `uuid 1`, `time 0.3`, `lopdf 0.48`, `kamadak-exif 0.6`, `zip 9`, `thiserror 2`, `tracing 0.1`, `insta 1.49` (`yaml`), `rstest 0.29`, `tempfile 3.27`.

**Spec:** [2026-12-24-explorerrs-design.md](../specs/2026-12-24-explorerrs-design.md)

## Global Constraints

- Inherits all Global Constraints from Milestones 1–3 (strict Clippy deny rules, `#![deny(missing_docs)]` on `explorer-ai`, `thiserror` only in library crate, zero `unwrap()`/`expect()` in production).
- **Allowed v1 AI operations ONLY:** `PlanOp::{CreateDir, Move, MoveAndRename}` (`MoveAndRename` ONLY on single ambiguous-named files when enabled). **NO deletions, NO Recycle Bin moves, NO dissolving pre-existing directories (`PreserveExistingDirs`).**
- **Deterministic containment:** free-text prompts NEVER relax `SafetyPolicy { source_roots, allowed_target_roots }`.
- **Hard guards (pre-LLM):** forbidden OS paths (`C:\Windows`, `Program Files`, `Program Files (x86)`, `ProgramData`, `$RECYCLE.BIN`, `System Volume Information`, `AppData` root), `AtomicUnit` project/app folders (`.git`, `Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod`, `*.sln`, `.obsidian`, `node_modules`, `.venv`), and secret files (`.env*`, `*.pem`, `*.key`, `*.pfx`, `*.p12`, `*.kdbx`, `id_rsa*`, `id_ed25519*`, `*secret*`, `*password*`, `*sifre*`, `*token*`, browser profiles).
- **OneDrive safety:** `EntryFlags::CLOUD_PLACEHOLDER` files MUST NEVER be opened in Pass-2 extraction; AI Organizer shows an explicit warning and excludes them by default unless user unchecks exclusion.
- **Bounded Pass-2 reads:** ≤ **4,096 bytes** read per file, ≤ **300 chars** normalized summary, max **200 files** per scan; "Deep Summary" applies the exact same 4 KB / 300-char bound to all readable non-secret local files.
- **Cloud 2-step gate + `PiiRedactor`:** cloud providers require explicit user confirmation after local scan with item/snippet counts, token estimate, and outbound preview; all cloud snippets pass through `redact_for_cloud`.
- **WAL Journal:** `%LOCALAPPDATA%\ExplorerRS\journals\<uuid>.jsonl`, `sync_data()` per intent/commit, retains last **20** transactions, never overwrites existing targets (`AutoRename` or `Skip`), detects incomplete `InProgress` journals on startup for crash recovery.

## Review Focus

- **LLM hallucinating a path-traversal escape, protected system path, or move inside an `AtomicUnit`:** `OrganizationPlan<Draft>::validate` must reject `..\..\Windows\...`, `C:\Windows\...`, and any `src` inside a detected `.git`/`Cargo.toml` repo with specific `PlanValidationError` variants.
- **Circular folder move (`A` -> `A/sub/A`) or destination collision (two different files mapped to `Finans/fatura.pdf`):** validator must reject circular moves and deterministically resolve duplicate/existing destinations via `AutoRename` (`fatura (2).pdf`) — never overwriting.
- **Locked file mid-execution (`ERROR_SHARING_VIOLATION` / simulated failure) and crash recovery:** partial execution must record `Failed` for the locked item, finish independent ops cleanly, and allow `undo_transaction` to revert only `Committed` entries in reverse order and remove only `CreatedDir` directories that are empty.
- **Secret leakage into cloud Pass-2 summaries:** `.env` / `id_rsa` / `*password*` files must never be read, and an API key (`sk-...`), PEM header, or IBAN inside an ambiguous `notlar.txt` must be replaced with `[REDACTED]` by `redact_for_cloud`.
- **Large 600-file folder chunking consistency:** `ChunkedPlanner` must split scans > 500 items into 250–350 item batches and pass previously established top-level category folders into subsequent batch prompts so categories do not fracture.

---

## File Structure

- Modify: `Cargo.toml` — add `crates/explorer-ai` member + `reqwest`, `uuid`, `time`, `lopdf`, `kamadak-exif`, `insta` workspace deps.
- Create: `crates/explorer-ai/Cargo.toml`, `crates/explorer-ai/src/lib.rs` — library root (`#![deny(missing_docs)]`).
- Create: `crates/explorer-ai/src/error.rs` — `AiError`, `PlanValidationError` (`thiserror`).
- Create: `crates/explorer-ai/src/guard.rs` — forbidden system paths, `AtomicUnitKind` detector, secret-file filter.
- Create: `crates/explorer-ai/src/ambiguity.rs` — bilingual (`tr` + `en`) ambiguous filename detector.
- Create: `crates/explorer-ai/src/extract.rs` — bounded 4 KB / 300-char local extractors (text, PDF `lopdf`, DOCX/XLSX `zip`, EXIF `kamadak-exif`).
- Create: `crates/explorer-ai/src/redact.rs` — deterministic `redact_for_cloud(&str) -> Cow<'_, str>` PII/secret masker.
- Create: `crates/explorer-ai/src/scanner.rs` — `ScanConfig`, `ScanDepth`, `ScannedItem`, `ScanSnapshot`, `TokenEstimate`, tiered local scanner.
- Create: `crates/explorer-ai/src/plan.rs` — `PlanOp`, `ConflictStrategy`, `SafetyPolicy`, `ApprovalSelection`, Type-State `OrganizationPlan<Draft|Validated|Approved>`, `ExecutionReport`.
- Create: `crates/explorer-ai/src/journal.rs` — persistent append-only JSONL WAL `JournalStore`, `undo_transaction`, `find_incomplete_transactions`, 20-transaction retention pruning.
- Create: `crates/explorer-ai/src/provider.rs` — `AiProvider` trait, `OpenAiCompatProvider`, `GeminiProvider`, `ClaudeProvider`, `OrganizationPreset`, `ChunkedPlanner`, prompt & JSON schema builders.
- Create: `crates/explorer-ai/tests/ai_organizer_integration.rs` — end-to-end mocked-provider scan → validate → approve → execute → undo → crash-recovery tests + `insta` YAML snapshots.
- Create: `crates/explorer-app/src/ai_drawer.rs` — GPUI AI Organizer drawer (2-step cloud gate, outbound preview modal, Before/After approval tree, rename diff badges, progress bar, 1-click Undo, startup crash-recovery banner).
- Create: `crates/explorer-app/src/settings_modal.rs` — AI provider config (OpenAI/Ollama/LM Studio/Gemini/Claude + Credential Manager API key input, locale, theme, RAM cache caps).
- Modify: `crates/explorer-app/Cargo.toml`, `crates/explorer-app/src/shell.rs`, `crates/explorer-app/src/toolbar.rs` — wire AI Organizer drawer (`Ctrl+Shift+O`) and settings modal.

---

### Task 1: Guards, Bilingual Ambiguity Heuristics, Bounded Extractors & PII Redactor (`explorer-ai`)

**Files:**
- Modify: `Cargo.toml`
- Create: `crates/explorer-ai/Cargo.toml`
- Create: `crates/explorer-ai/src/lib.rs`
- Create: `crates/explorer-ai/src/error.rs`
- Create: `crates/explorer-ai/src/guard.rs`
- Create: `crates/explorer-ai/src/ambiguity.rs`
- Create: `crates/explorer-ai/src/extract.rs`
- Create: `crates/explorer-ai/src/redact.rs`

**Interfaces:**
- Consumes: Milestone 1 `explorer-fs` (`FileEntry`, `EntryFlags`, `FsError`).
- Produces:
  - `AiError`, `PlanValidationError`
  - `AtomicUnitKind::{GitRepo, RustCrate, NodeProject, PythonProject, GoModule, DotNetSolution, ObsidianVault, InstalledApp}`
  - `is_forbidden_system_path(path: &Path) -> bool`
  - `detect_atomic_unit(entries: &[FileEntry]) -> Option<AtomicUnitKind>`
  - `is_secret_file(path: &Path) -> bool`
  - `is_ambiguous_filename(name: &str) -> bool`
  - `extract_bounded_summary(path: &Path, flags: EntryFlags) -> Option<CompactString>` (reads ≤ 4096 bytes, outputs ≤ 300 chars; returns `None` for `CLOUD_PLACEHOLDER` or `is_secret_file`)
  - `redact_for_cloud(input: &str) -> Cow<'_, str>`

- [ ] **Step 1: Write failing unit & snapshot tests (`rstest` + `insta`)**

Pin Review Focus #4 (secret exclusion & PII redaction) and cloud/bounds safety:
- `guard::blocks_windows_program_files_appdata_and_recycle_bin`
- `guard::detects_git_cargo_node_and_obsidian_atomic_units`
- `guard::flags_env_pem_key_id_rsa_kdbx_and_turkish_sifre_as_secret`
- `ambiguity::detects_turkish_and_english_generic_filenames` (`"IMG_4021.jpg"`, `"WhatsApp Image 2026-01-01.jpeg"`, `"scan_001.pdf"`, `"Yeni Metin Belgesi.txt"`, `"Belge1.docx"`, `"Untitled.md"`, `"a1b2c3d4e5f6a7b8.pdf"` -> `true`; `"2026_Mart_Kira_Faturasi.pdf"`, `"Cargo.toml"` -> `false`).
- `extract::skips_cloud_placeholders_and_secret_files_without_reading`
- `extract::caps_plain_text_docx_and_exif_summaries_at_300_chars`
- `redact::masks_api_keys_pem_headers_iban_tckn_and_passwords` (verified with `insta::assert_yaml_snapshot!`).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-ai`
Expected: FAIL (`explorer-ai` not yet created).

- [ ] **Step 3: Implement `error.rs`, `guard.rs`, `ambiguity.rs`, `extract.rs`, and `redact.rs`**

- `extract.rs`: open text files with `Read::take(4096)` (never `read_to_string` unbounded); for DOCX/XLSX/PPTX read `docProps/core.xml` capped at 8 KB inside `zip::ZipArchive`; for PDF inspect `Info` dictionary + first page text via `lopdf` skipping encrypted or > 20 MB files; for images read EXIF `DateTimeOriginal`, `Model`, and dimensions via `kamadak-exif`.
- `redact.rs`: return `Cow::Borrowed` when no sensitive pattern matches (zero allocation on clean text); mask OpenAI/Anthropic/GitHub/AWS token prefixes, `-----BEGIN .* PRIVATE KEY-----`, `password=`/`token=`/`secret=` assignments, TR IBAN (`TR\d{24}`), 16-digit card numbers, and 11-digit TCKN sequences with `[REDACTED]`.

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-ai
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 1**

```powershell
git add Cargo.toml Cargo.lock crates/explorer-ai
git commit -m "feat(explorer-ai): add system/project/secret guards, bilingual ambiguity detection, bounded extractors, and PII redactor"
```

---

### Task 2: Tiered Local Scanner & Token Estimator (`explorer-ai`)

**Files:**
- Create: `crates/explorer-ai/src/scanner.rs`
- Modify: `crates/explorer-ai/src/lib.rs`

**Interfaces:**
- Consumes: Task 1 (`guard`, `ambiguity`, `extract`, `redact`), Milestone 1 `explorer-fs` (`stream_directory`, `ExtInterner`, `EntryFlags`).
- Produces:
  - `ScanDepth::{TopLevelOnly, Levels(u8), Unlimited}`
  - `ScanConfig { pub source_roots: Vec<PathBuf>, pub max_depth: ScanDepth, pub deep_summary: bool, pub exclude_cloud_placeholders: bool, pub max_peek_files: usize }` (default `max_peek_files = 200`)
  - `ScannedItem { pub rel_path: CompactString, pub root_index: usize, pub is_dir: bool, pub is_atomic_unit: bool, pub atomic_kind: Option<AtomicUnitKind>, pub is_cloud_placeholder: bool, pub is_ambiguous: bool, pub size: u64, pub modified_ns: i64, pub local_summary: Option<CompactString> }`
  - `ScanSnapshot { pub roots: Vec<PathBuf>, pub items: Vec<ScannedItem>, pub cloud_placeholder_count: usize, pub peeked_count: usize, pub skipped_forbidden: usize }`
  - `TokenEstimate { pub item_count: usize, pub snippet_count: usize, pub estimated_input_tokens: usize }`
  - `scan_for_organization(cfg: &ScanConfig, interner: &ExtInterner, cancel: &AtomicBool) -> Result<ScanSnapshot, AiError>`
  - `estimate_tokens(snapshot: &ScanSnapshot, include_snippets: bool) -> TokenEstimate`

- [ ] **Step 1: Write failing integration tests in `scanner.rs`**

- `scanner::stops_descending_into_atomic_git_or_cargo_projects`: create `TempDir` containing `my_repo/.git/` + `my_repo/src/main.rs` and `loose_scan_001.txt`; assert `my_repo` appears as ONE `is_atomic_unit = true` item and `my_repo/src/main.rs` is NOT emitted separately.
- `scanner::rejects_forbidden_system_root_immediately` (`C:\Windows` returns `Err(AiError::Validation(PlanValidationError::ForbiddenSystemPath(_)))`).
- `scanner::peeks_only_ambiguous_files_by_default_and_respects_max_peek_budget`
- `scanner::deep_summary_peeks_non_ambiguous_files_under_same_4kb_cap`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-ai scanner`
Expected: FAIL (`scanner` not defined).

- [ ] **Step 3: Implement `scanner.rs`**

Walk `source_roots` skipping reparse-point cycles, checking `is_forbidden_system_path` before entering any root or subdirectory, tagging `AtomicUnit` directories without recursing inside them, tracking `cloud_placeholder_count`, and running Pass-2 `extract_bounded_summary` only up to `max_peek_files`.

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-ai
cargo xtask lint
```
Expected: PASS with 0 warnings.

- [ ] **Step 5: Commit Task 2**

```powershell
git add crates/explorer-ai
git commit -m "feat(explorer-ai): implement tiered local scanner with AtomicUnit protection and token estimator"
```

---

### Task 3: Type-State Plan Lifecycle, Deterministic `SafetyPolicy` Validator & Persistent WAL Undo (`explorer-ai`)

**Files:**
- Create: `crates/explorer-ai/src/plan.rs`
- Create: `crates/explorer-ai/src/journal.rs`
- Modify: `crates/explorer-ai/src/lib.rs`

**Interfaces:**
- Consumes: Task 1–2 (`ScanSnapshot`, `guard`, `AiError`, `PlanValidationError`), Milestone 1 `explorer-fs` (`move_same_volume_atomic`, `move_cross_volume_safe`, `canonicalize_win32`).
- Produces:
  - `PlanOp::{CreateDir { path: PathBuf }, Move { src: PathBuf, dst: PathBuf, reason: String }, MoveAndRename { src: PathBuf, dst: PathBuf, reason: String }}`
  - `ConflictResolution::{None, AutoRenamed { original_dst: PathBuf, resolved_dst: PathBuf }, SkippedExisting}`
  - `SafetyPolicy { pub source_roots: Vec<PathBuf>, pub allowed_target_roots: Vec<PathBuf>, pub allow_rename_ambiguous: bool, pub exclude_cloud_placeholders: bool }`
  - `ApprovalSelection { pub enabled_op_ids: HashSet<usize>, pub renamed_target_dirs: HashMap<PathBuf, PathBuf> }`
  - Type-State: `OrganizationPlan<Draft>::validate(self, &ScanSnapshot, &SafetyPolicy) -> Result<OrganizationPlan<Validated>, PlanValidationError>` -> `approve(self, &ApprovalSelection) -> Result<OrganizationPlan<Approved>, AiError>` -> `execute(self, &JournalStore, &AtomicBool, Option<&Sender<ExecProgress>>) -> Result<ExecutionReport, AiError>`
  - `JournalStore` (`new(dir: PathBuf, max_retained: usize)` [default `20`], `undo_transaction(&self, tx_id: Uuid) -> Result<UndoReport, AiError>`, `find_incomplete_transactions(&self) -> Result<Vec<TransactionSummary>, AiError>`, `list_recent(&self) -> Result<Vec<TransactionSummary>, AiError>`)

- [ ] **Step 1: Write failing unit & integration tests**

Pin Review Focus #1 (traversal/system/`AtomicUnit`), #2 (circular moves & destination collisions), and #3 (locked file partial failure, WAL undo, crash recovery):
- `plan_validator::rejects_path_traversal_outside_allowed_target_roots` (`..\escape.pdf` -> `Err(PlanValidationError::TargetOutsideAllowedRoots(_))`).
- `plan_validator::rejects_src_inside_atomic_unit_and_circular_folder_moves` (`A -> A/sub/A` -> `Err(PlanValidationError::CircularMove { .. })`).
- `plan_validator::downgrades_move_and_rename_to_move_when_rename_disabled_or_not_ambiguous`
- `plan_validator::resolves_duplicate_and_existing_dst_via_deterministic_auto_rename` (two files -> `fatura.pdf` and `fatura (2).pdf`; never overwrites).
- `journal::executes_plan_and_one_click_undo_restores_exact_original_tree_and_removes_created_dirs_only` (pre-existing empty dirs preserved!).
- `journal::handles_locked_file_gracefully_and_reverts_only_committed_entries_on_undo` (open exclusive read/write handle on one file in Windows to trigger sharing violation; verify other files move cleanly and undo reverses only committed ones).
- `journal::detects_incomplete_in_progress_journal_for_crash_recovery_and_prunes_beyond_20`
- Doc-test (`compile_fail`) proving `OrganizationPlan<Draft>` cannot call `.execute(...)`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-ai`
Expected: FAIL (`plan` / `journal` not defined).

- [ ] **Step 3: Implement `plan.rs` and `journal.rs`**

- Strictly separate `Draft`, `Validated`, `Approved` marker structs with `PhantomData<State>` (`rust-best-practices` Ch. 7).
- `JournalStore` writes append-only JSONL lines (`Header`, `CreatedDir`, `Intent`, `Committed`, `Failed`, `Completed`) calling `file.sync_data()?` after `Intent` and `Committed`.
- `undo_transaction` reads the journal, replays `Committed` moves in strict reverse order (`dst -> src` using `move_same_volume_atomic` / `move_cross_volume_safe`), removes only `CreatedDir` paths if empty (`remove_dir`), appends `RolledBack`, and prunes oldest completed journals beyond `max_retained` (20).

- [ ] **Step 4: Run tests, doc-tests (`compile_fail`), and lint**

Run:
```powershell
cargo test -p explorer-ai
cargo test -p explorer-ai --doc
cargo xtask lint
```
Expected: PASS with 0 warnings (including `compile_fail` Type-State doc-test).

- [ ] **Step 5: Commit Task 3**

```powershell
git add crates/explorer-ai
git commit -m "feat(explorer-ai): implement Type-State plan validator and crash-safe WAL Undo journal"
```

---

### Task 4: Hybrid `AiProvider` Adapters & Hierarchical `ChunkedPlanner` (`explorer-ai`)

**Files:**
- Create: `crates/explorer-ai/src/provider.rs`
- Create: `crates/explorer-ai/tests/ai_organizer_integration.rs`
- Modify: `crates/explorer-ai/src/lib.rs`

**Interfaces:**
- Consumes: Task 1–3 (`ScanSnapshot`, `OrganizationPlan<Draft>`, `redact_for_cloud`, `AiError`), Milestone 1 (`Locale`, `AiLanguageMode`, `CredentialStore`).
- Produces:
  - `ProviderKind::{OpenAiCompat, Gemini, Claude}`
  - `ProviderConfig { pub id: CompactString, pub kind: ProviderKind, pub base_url: String, pub model: String, pub is_local: bool }`
  - `OrganizationPreset::{GeneralCleanup, DownloadsOrganizer, DeveloperWorkspace, MediaAndDocs}`
  - `PlanRequest { pub snapshot_items: Vec<PromptItem>, pub ui_locale: Locale, pub language_mode: AiLanguageMode, pub preset: OrganizationPreset, pub custom_instruction: Option<String>, pub allow_rename_ambiguous: bool, pub existing_categories: Vec<String> }`
  - `pub trait AiProvider: Send + Sync { fn id(&self) -> &str; fn is_local(&self) -> bool; fn propose_plan<'a>(&'a self, req: &'a PlanRequest) -> Pin<Box<dyn Future<Output = Result<RawAiPlan, AiError>> + Send + 'a>>; }`
  - `OpenAiCompatProvider`, `GeminiProvider`, `ClaudeProvider`
  - `ChunkedPlanner` (`plan_snapshot(provider: &dyn AiProvider, snapshot: &ScanSnapshot, opts: &PlannerOptions, include_snippets: bool, cancel: &AtomicBool) -> Result<OrganizationPlan<Draft>, AiError>`)

- [ ] **Step 1: Write failing unit, snapshot (`insta`), and integration tests**

Pin Review Focus #5 (600-item chunking consistency) and cloud redaction enforcement:
- `provider::builds_deterministic_prompt_payload_and_redacts_snippets_for_cloud_only` (`insta::assert_yaml_snapshot!` verifying cloud payload masks secrets while local Ollama payload keeps bounded local snippet; verifies `tr`/`en` language directive).
- `provider::parses_openai_gemini_and_claude_structured_json_responses` (offline fixture tests for all 3 wire formats + malformed JSON -> `Err(AiError::InvalidResponse(_))`).
- `chunked_planner::splits_600_items_into_consistent_chunks_sharing_taxonomy`: mock `AiProvider` receiving 600 items asserts 2 calls (`<= 350` items each) and verifies call #2 receives `existing_categories` produced by call #1.
- `ai_organizer_integration::full_end_to_end_scan_plan_validate_approve_execute_undo`: mock provider on a real `TempDir` containing a `.git` repo, ambiguous `scan_001.pdf` + `notlar.txt` with secret token, normal `fatura.pdf`, and existing collision — verifies repo untouched, secret redacted before provider sees it, files organized, and 1-click Undo restores initial directory 100%.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-ai`
Expected: FAIL (`provider` not defined).

- [ ] **Step 3: Implement `provider.rs`**

- Use shared `reqwest::Client` (`rustls` TLS, explicit connect/request timeouts).
- `OpenAiCompatProvider`: POST `{base_url}/chat/completions` with `response_format: { "type": "json_object" }`, optional `Authorization: Bearer` header (omitted for keyless Ollama/LM Studio).
- `GeminiProvider`: POST `https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent` with `generationConfig.responseMimeType = "application/json"`.
- `ClaudeProvider`: POST `https://api.anthropic.com/v1/messages` with `tool_choice` forced to a structured `propose_organization_plan` tool schema.
- `ChunkedPlanner`: when `items.len() <= 500`, run single request; when `> 500`, group by extension/parent cluster into `300`-item chunks, passing deduplicated target category folders from earlier chunks into `PlanRequest.existing_categories`.

- [ ] **Step 4: Run tests and lint**

Run:
```powershell
cargo test -p explorer-ai
cargo xtask lint
```
Expected: PASS with 0 warnings (review and commit generated `insta` YAML snapshots!).

- [ ] **Step 5: Commit Task 4**

```powershell
git add crates/explorer-ai
git commit -m "feat(explorer-ai): add OpenAI/Ollama, Gemini, and Claude providers with hierarchical ChunkedPlanner"
```

---

### Task 5: Interactive GPUI AI Organizer Drawer, Settings Modal & Crash Recovery Banner (`explorer-app`)

**Files:**
- Modify: `crates/explorer-app/Cargo.toml`
- Create: `crates/explorer-app/src/ai_drawer.rs`
- Create: `crates/explorer-app/src/settings_modal.rs`
- Modify: `crates/explorer-app/src/shell.rs`
- Modify: `crates/explorer-app/src/toolbar.rs`

**Interfaces:**
- Consumes: Tasks 1–4 (`scan_for_organization`, `estimate_tokens`, `ChunkedPlanner`, `OrganizationPlan`, `JournalStore`, `AiProvider`), Milestone 1 (`WindowsCredentialStore`, `AppSettings`, `tr`), Milestone 2 (`ExplorerWindow`, `RightDrawer::AiOrganizer`).
- Produces:
  - `AiDrawerStage::{Idle, Scanning, CloudPrivacyGate { snapshot, estimate, include_snippets }, Planning, Reviewing(OrganizationPlan<Validated>), Executing, Done(ExecutionReport), Error(String)}`
  - `AiDrawerView` GPUI component implementing the 2-step cloud privacy gate, outbound payload preview modal, interactive Before/After tree with per-category & per-item checkboxes, rename diff badges (`old → new`), editable destination folder names, OneDrive placeholder warning banner, execution progress bar, and 1-click Undo history list.
  - `SettingsModal` GPUI component managing provider profiles, Credential Manager API keys (never written to TOML), `tr`/`en` language, theme, and RAM cache caps.
  - Startup check in `shell.rs` calling `journal_store.find_incomplete_transactions()` to render the crash-recovery rollback banner.

- [ ] **Step 1: Write failing unit tests for `AiDrawerStage` state machine transitions in `ai_drawer.rs`**

- `ai_drawer::cloud_provider_stops_at_privacy_gate_after_scan`: verify `on_scan_complete(snapshot, is_local = false)` transitions to `AiDrawerStage::CloudPrivacyGate` (never auto-dispatches to cloud).
- `ai_drawer::local_provider_can_auto_proceed_to_planning`: verify `on_scan_complete(snapshot, is_local = true, auto_proceed = true)` transitions directly to `AiDrawerStage::Planning`.
- `ai_drawer::toggling_category_checkbox_updates_approval_selection`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p explorer-app ai_drawer`
Expected: FAIL (`ai_drawer` not defined).

- [ ] **Step 3: Implement `ai_drawer.rs`, `settings_modal.rs`, and wire into `shell.rs` / `toolbar.rs`**

- Wire `Ctrl+Shift+O` and toolbar `✨ AI Organizer` button to open `RightDrawer::AiOrganizer`.
- Provide explicit UI controls for: single vs multi-folder `source_roots` + explicit `allowed_target_roots` picker, `ScanDepth`, `OrganizationPreset`, optional custom instruction, `"Belirsiz adları düzelt"` (`allow_rename_ambiguous`), `"Derin Özet"` (`deep_summary`), `"Klasör adları: Arayüz dili | Mevcut klasör dili"`, and OneDrive cloud-placeholder warning/exclusion toggle.
- After execution or Undo completes, trigger an immediate soft refresh on all open tabs pointing to affected directories.

- [ ] **Step 4: Run full workspace verification gate (all 4 Milestones)**

Run:
```powershell
cargo xtask lint
cargo xtask test
cargo build --release --workspace
cargo run --release -p explorer-app -- --measure-idle-ram
```
Expected: All workspace lints, unit tests, snapshot tests, doc-tests (`compile_fail` included), integration tests, and release builds PASS with 0 warnings; idle RAM stays ≤ 45 MB.

- [ ] **Step 5: Commit Task 5**

```powershell
git add crates/explorer-app
git commit -m "feat(explorer-app): add interactive AI Organizer drawer, provider settings modal, and crash-safe Undo UI"
```
