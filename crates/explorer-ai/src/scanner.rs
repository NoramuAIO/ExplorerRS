//! Tiered local directory scanner and token estimator for AI organization.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use compact_str::CompactString;
use crossbeam_channel::unbounded;
use explorer_fs::{EntryFlags, ExtInterner, FileEntry, ReadOptions, stream_directory};

use crate::ambiguity::is_ambiguous_filename;
use crate::error::{AiError, PlanValidationError};
use crate::extract::extract_bounded_summary;
use crate::guard::{AtomicUnitKind, detect_atomic_unit, is_forbidden_system_path, is_secret_file};

/// Approximate token overhead per item metadata line (path, size, flags, separators).
const BASE_ITEM_TOKENS: usize = 12;

/// Approximate characters per LLM token for path/summary estimation.
const CHARS_PER_TOKEN: usize = 4;

/// Maximum directory recursion depth for [`scan_for_organization`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default)]
pub enum ScanDepth {
    /// Inspect only immediate children of each source root.
    TopLevelOnly,
    /// Descend up to `u8` nested directory levels below each source root.
    Levels(u8),
    /// Descend without a fixed depth cap (still stopping at atomic units and reparse points).
    #[default]
    Unlimited,
}

/// Configuration for [`scan_for_organization`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanConfig {
    /// Source root directories to scan.
    pub source_roots: Vec<PathBuf>,
    /// Maximum directory recursion depth.
    pub max_depth: ScanDepth,
    /// When `true`, also extract bounded Pass-2 summaries for non-ambiguous files.
    pub deep_summary: bool,
    /// When `true`, omit cloud-only placeholder entries from [`ScanSnapshot::items`].
    pub exclude_cloud_placeholders: bool,
    /// Maximum number of files inspected in Pass-2 content extraction per scan.
    pub max_peek_files: usize,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            source_roots: Vec::new(),
            max_depth: ScanDepth::Unlimited,
            deep_summary: false,
            exclude_cloud_placeholders: false,
            max_peek_files: 200,
        }
    }
}

/// Metadata and optional bounded summary for a single scanned file or directory.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ScannedItem {
    /// Forward-slash-delimited path relative to `roots[root_index]`.
    pub rel_path: CompactString,
    /// Index into [`ScanSnapshot::roots`].
    pub root_index: usize,
    /// `true` if this entry is a directory.
    pub is_dir: bool,
    /// `true` if this directory is an atomic project or application unit.
    pub is_atomic_unit: bool,
    /// Detected atomic unit classification when `is_atomic_unit` is `true`.
    pub atomic_kind: Option<AtomicUnitKind>,
    /// `true` if this entry is a cloud-only placeholder (`OneDrive` Files On-Demand).
    pub is_cloud_placeholder: bool,
    /// `true` if the filename matched ambiguous-name heuristics.
    pub is_ambiguous: bool,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Last modification timestamp in nanoseconds since the Unix epoch.
    pub modified_ns: i64,
    /// Bounded Pass-2 local content summary (`<= 300` chars), if extracted.
    pub local_summary: Option<CompactString>,
}

/// Result of a tiered local scan across one or more source roots.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScanSnapshot {
    /// Source roots indexed by [`ScannedItem::root_index`].
    pub roots: Vec<PathBuf>,
    /// Scanned files and directories (atomic units appear as single directory items).
    pub items: Vec<ScannedItem>,
    /// Total number of cloud-only placeholder entries encountered.
    pub cloud_placeholder_count: usize,
    /// Number of files inspected in Pass-2 content extraction.
    pub peeked_count: usize,
    /// Number of forbidden system subdirectories skipped during traversal.
    pub skipped_forbidden: usize,
}

/// Estimated prompt size for sending a [`ScanSnapshot`] to an AI planner.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub struct TokenEstimate {
    /// Number of items included in the prompt.
    pub item_count: usize,
    /// Number of items with a Pass-2 summary included in the prompt.
    pub snippet_count: usize,
    /// Approximate input token count.
    pub estimated_input_tokens: usize,
}

struct DirFrame {
    path: PathBuf,
    rel_prefix: CompactString,
    depth: u8,
    entries: Vec<FileEntry>,
}

/// Performs a tiered local scan of `cfg.source_roots` for AI organization planning.
///
/// # Errors
///
/// Returns [`AiError::Validation`] if any source root is a forbidden system path,
/// [`AiError::Cancelled`] if `cancel` is set, or [`AiError::Fs`] / [`AiError::Io`] on
/// root enumeration failures.
pub fn scan_for_organization(
    cfg: &ScanConfig,
    interner: &ExtInterner,
    cancel: &AtomicBool,
) -> Result<ScanSnapshot, AiError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(AiError::Cancelled);
    }

    for root in &cfg.source_roots {
        if is_forbidden_system_path(root) {
            return Err(AiError::Validation(
                PlanValidationError::ForbiddenSystemPath(root.display().to_string()),
            ));
        }
    }

    let mut snapshot = ScanSnapshot {
        roots: cfg.source_roots.clone(),
        ..ScanSnapshot::default()
    };

    for (root_index, root) in cfg.source_roots.iter().enumerate() {
        scan_root(root, root_index, cfg, interner, cancel, &mut snapshot)?;
    }

    Ok(snapshot)
}

fn scan_root(
    root: &Path,
    root_index: usize,
    cfg: &ScanConfig,
    interner: &ExtInterner,
    cancel: &AtomicBool,
    snapshot: &mut ScanSnapshot,
) -> Result<(), AiError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(AiError::Cancelled);
    }

    let root_entries = read_dir_entries(root, interner)?;
    if let Some(kind) = detect_atomic_unit(&root_entries) {
        snapshot.items.push(ScannedItem {
            rel_path: CompactString::const_new(""),
            root_index,
            is_dir: true,
            is_atomic_unit: true,
            atomic_kind: Some(kind),
            is_cloud_placeholder: false,
            is_ambiguous: false,
            size: 0,
            modified_ns: 0,
            local_summary: None,
        });
        return Ok(());
    }

    let mut stack = vec![DirFrame {
        path: root.to_path_buf(),
        rel_prefix: CompactString::const_new(""),
        depth: 0,
        entries: root_entries,
    }];

    while let Some(frame) = stack.pop() {
        let mut subdirs_to_push = Vec::new();

        for entry in frame.entries {
            if cancel.load(Ordering::Relaxed) {
                return Err(AiError::Cancelled);
            }

            let is_cloud = entry.flags.is_cloud_placeholder();
            if is_cloud {
                snapshot.cloud_placeholder_count += 1;
                if cfg.exclude_cloud_placeholders {
                    continue;
                }
            }

            let item_path = frame.path.join(entry.name.as_str());
            let rel_path = join_rel_path(&frame.rel_prefix, &entry.name);

            if entry.flags.is_dir() {
                if let Some(sub_frame) = process_dir_entry(
                    &item_path,
                    rel_path,
                    root_index,
                    &entry,
                    is_cloud,
                    frame.depth,
                    cfg,
                    interner,
                    snapshot,
                ) {
                    subdirs_to_push.push(sub_frame);
                }
            } else {
                process_file_entry(
                    &item_path, rel_path, root_index, &entry, is_cloud, cfg, snapshot,
                );
            }
        }

        // Push in reverse so DFS visits directories in their enumerated order.
        for sub in subdirs_to_push.into_iter().rev() {
            stack.push(sub);
        }
    }

    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn process_dir_entry(
    item_path: &Path,
    rel_path: CompactString,
    root_index: usize,
    entry: &FileEntry,
    is_cloud: bool,
    depth: u8,
    cfg: &ScanConfig,
    interner: &ExtInterner,
    snapshot: &mut ScanSnapshot,
) -> Option<DirFrame> {
    if is_forbidden_system_path(item_path) {
        snapshot.skipped_forbidden += 1;
        return None;
    }

    let is_reparse = entry
        .flags
        .intersects(EntryFlags::REPARSE | EntryFlags::SYMLINK);

    if is_reparse || is_cloud {
        snapshot.items.push(ScannedItem {
            rel_path,
            root_index,
            is_dir: true,
            is_atomic_unit: false,
            atomic_kind: None,
            is_cloud_placeholder: is_cloud,
            is_ambiguous: false,
            size: 0,
            modified_ns: entry.modified_ns,
            local_summary: None,
        });
        return None;
    }

    let child_entries = read_dir_entries(item_path, interner).unwrap_or_default();
    let atomic_kind = detect_atomic_unit(&child_entries);
    let is_atomic_unit = atomic_kind.is_some();

    snapshot.items.push(ScannedItem {
        rel_path: rel_path.clone(),
        root_index,
        is_dir: true,
        is_atomic_unit,
        atomic_kind,
        is_cloud_placeholder: false,
        is_ambiguous: false,
        size: 0,
        modified_ns: entry.modified_ns,
        local_summary: None,
    });

    if !is_atomic_unit && can_descend(cfg.max_depth, depth) {
        Some(DirFrame {
            path: item_path.to_path_buf(),
            rel_prefix: rel_path,
            depth: depth.saturating_add(1),
            entries: child_entries,
        })
    } else {
        None
    }
}

fn process_file_entry(
    item_path: &Path,
    rel_path: CompactString,
    root_index: usize,
    entry: &FileEntry,
    is_cloud: bool,
    cfg: &ScanConfig,
    snapshot: &mut ScanSnapshot,
) {
    let is_reparse = entry
        .flags
        .intersects(EntryFlags::REPARSE | EntryFlags::SYMLINK);
    let is_secret = is_secret_file(item_path);
    let is_ambiguous = !is_secret && is_ambiguous_filename(&entry.name);
    let should_peek = !is_cloud
        && !is_reparse
        && !is_secret
        && snapshot.peeked_count < cfg.max_peek_files
        && (cfg.deep_summary || is_ambiguous);

    let local_summary = if should_peek {
        snapshot.peeked_count += 1;
        extract_bounded_summary(item_path, entry.flags)
    } else {
        None
    };

    snapshot.items.push(ScannedItem {
        rel_path,
        root_index,
        is_dir: false,
        is_atomic_unit: false,
        atomic_kind: None,
        is_cloud_placeholder: is_cloud,
        is_ambiguous,
        size: entry.size,
        modified_ns: entry.modified_ns,
        local_summary,
    });
}

/// Estimates prompt item counts and approximate input tokens for `snapshot`.
#[must_use]
pub fn estimate_tokens(snapshot: &ScanSnapshot, include_snippets: bool) -> TokenEstimate {
    let item_count = snapshot.items.len();
    let mut snippet_count = 0usize;
    let mut estimated_input_tokens = 0usize;

    for item in &snapshot.items {
        estimated_input_tokens += BASE_ITEM_TOKENS + item.rel_path.len().div_ceil(CHARS_PER_TOKEN);
        if include_snippets && let Some(summary) = &item.local_summary {
            snippet_count += 1;
            estimated_input_tokens += summary.len().div_ceil(CHARS_PER_TOKEN) + 2;
        }
    }

    TokenEstimate {
        item_count,
        snippet_count,
        estimated_input_tokens,
    }
}

fn read_dir_entries(dir: &Path, interner: &ExtInterner) -> Result<Vec<FileEntry>, AiError> {
    let current_gen = AtomicU64::new(1);
    let (tx, rx) = unbounded();
    let opts = ReadOptions {
        include_hidden: true,
        include_system: false,
        ..ReadOptions::default()
    };

    stream_directory(dir, interner, opts, 1, &current_gen, &tx)?;
    drop(tx);

    let mut entries = Vec::new();
    for chunk in rx {
        entries.extend(chunk.entries);
    }
    Ok(entries)
}

fn join_rel_path(prefix: &str, name: &str) -> CompactString {
    if prefix.is_empty() {
        CompactString::from(name)
    } else {
        let mut out = CompactString::with_capacity(prefix.len() + 1 + name.len());
        out.push_str(prefix);
        out.push('/');
        out.push_str(name);
        out
    }
}

const fn can_descend(max_depth: ScanDepth, current_depth: u8) -> bool {
    match max_depth {
        ScanDepth::TopLevelOnly => false,
        ScanDepth::Levels(limit) => current_depth < limit,
        ScanDepth::Unlimited => true,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;

    use explorer_fs::ExtInterner;
    use tempfile::TempDir;

    use super::*;
    use crate::error::PlanValidationError;

    fn test_tempdir() -> TempDir {
        // Windows `TempDir::new()` defaults to `%LOCALAPPDATA%\Temp`, which is under `AppData`
        // and intentionally rejected by `is_forbidden_system_path`.
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        fs::create_dir_all(&base).expect("create test-tmp");
        tempfile::tempdir_in(&base).expect("create tempdir")
    }

    #[test]
    fn stops_descending_into_atomic_git_or_cargo_projects() {
        let dir = test_tempdir();
        let repo = dir.path().join("my_repo");
        fs::create_dir_all(repo.join(".git")).expect("create .git");
        fs::create_dir_all(repo.join("src")).expect("create src");
        fs::write(repo.join("src").join("main.rs"), "fn main() {}\n").expect("write main.rs");
        fs::write(
            dir.path().join("loose_scan_001.txt"),
            "Invoice #42 for office supplies",
        )
        .expect("write loose file");

        let cfg = ScanConfig {
            source_roots: vec![dir.path().to_path_buf()],
            ..ScanConfig::default()
        };
        let interner = ExtInterner::new();
        let cancel = AtomicBool::new(false);

        let snap = scan_for_organization(&cfg, &interner, &cancel).expect("scan succeeds");

        let repo_item = snap
            .items
            .iter()
            .find(|item| item.rel_path == "my_repo")
            .expect("my_repo emitted");
        assert!(repo_item.is_dir);
        assert!(repo_item.is_atomic_unit);
        assert_eq!(repo_item.atomic_kind, Some(AtomicUnitKind::GitRepo));

        assert!(
            !snap
                .items
                .iter()
                .any(|item| item.rel_path.contains("main.rs") || item.rel_path.contains(".git")),
            "atomic unit children must not be emitted separately"
        );
        assert!(
            snap.items
                .iter()
                .any(|item| item.rel_path == "loose_scan_001.txt")
        );
    }

    #[test]
    fn treats_atomic_source_root_itself_as_atomic_unit_without_recursing() {
        let dir = test_tempdir();
        let repo = dir.path().join("direct_repo");
        fs::create_dir_all(repo.join(".git")).expect("create .git");
        fs::create_dir_all(repo.join("src")).expect("create src");
        fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").expect("write Cargo.toml");
        fs::write(repo.join("src").join("main.rs"), "fn main() {}\n").expect("write main.rs");

        let cfg = ScanConfig {
            source_roots: vec![repo],
            ..ScanConfig::default()
        };
        let interner = ExtInterner::new();
        let cancel = AtomicBool::new(false);

        let snap = scan_for_organization(&cfg, &interner, &cancel).expect("scan succeeds");
        assert_eq!(snap.items.len(), 1);
        let root_item = &snap.items[0];
        assert_eq!(root_item.rel_path, "");
        assert!(root_item.is_dir);
        assert!(root_item.is_atomic_unit);
        assert!(root_item.atomic_kind.is_some());
    }

    #[test]
    fn rejects_forbidden_system_root_immediately() {
        let cfg = ScanConfig {
            source_roots: vec![PathBuf::from(r"C:\Windows")],
            ..ScanConfig::default()
        };
        let interner = ExtInterner::new();
        let cancel = AtomicBool::new(false);

        let err = scan_for_organization(&cfg, &interner, &cancel)
            .expect_err("C:\\Windows must be rejected");
        assert!(matches!(
            err,
            AiError::Validation(PlanValidationError::ForbiddenSystemPath(_))
        ));
    }

    #[test]
    fn peeks_only_ambiguous_files_by_default_and_respects_max_peek_budget() {
        let dir = test_tempdir();
        fs::write(
            dir.path().join("quarterly_budget_2026.txt"),
            "Q1 revenue and expense breakdown",
        )
        .expect("write named file");

        for idx in 0..5 {
            fs::write(
                dir.path().join(format!("scan_{idx:03}.txt")),
                format!("Ambiguous document body {idx}"),
            )
            .expect("write ambiguous file");
        }

        let cfg = ScanConfig {
            source_roots: vec![dir.path().to_path_buf()],
            max_peek_files: 2,
            deep_summary: false,
            ..ScanConfig::default()
        };
        let interner = ExtInterner::new();
        let cancel = AtomicBool::new(false);

        let snap = scan_for_organization(&cfg, &interner, &cancel).expect("scan succeeds");

        let named = snap
            .items
            .iter()
            .find(|item| item.rel_path == "quarterly_budget_2026.txt")
            .expect("named file emitted");
        assert!(!named.is_ambiguous);
        assert_eq!(named.local_summary, None);

        assert_eq!(snap.peeked_count, 2);
        let peeked_items = snap
            .items
            .iter()
            .filter(|item| item.local_summary.is_some())
            .count();
        assert_eq!(peeked_items, 2);
    }

    #[test]
    fn deep_summary_peeks_non_ambiguous_files_under_same_4kb_cap() {
        let dir = test_tempdir();
        let large_body = "A".repeat(8192);
        fs::write(dir.path().join("quarterly_budget_2026.txt"), &large_body)
            .expect("write named large file");

        let cfg = ScanConfig {
            source_roots: vec![dir.path().to_path_buf()],
            deep_summary: true,
            max_peek_files: 200,
            ..ScanConfig::default()
        };
        let interner = ExtInterner::new();
        let cancel = AtomicBool::new(false);

        let snap = scan_for_organization(&cfg, &interner, &cancel).expect("scan succeeds");

        let named = snap
            .items
            .iter()
            .find(|item| item.rel_path == "quarterly_budget_2026.txt")
            .expect("named file emitted");
        assert!(!named.is_ambiguous);
        let summary = named
            .local_summary
            .as_deref()
            .expect("deep_summary should peek non-ambiguous file");
        assert!(summary.chars().count() <= 300);
        assert_ne!(summary, "");
        assert_eq!(snap.peeked_count, 1);

        let est_no_snip = estimate_tokens(&snap, false);
        let est_with_snip = estimate_tokens(&snap, true);
        assert_eq!(est_no_snip.snippet_count, 0);
        assert_eq!(est_with_snip.snippet_count, 1);
        assert!(est_with_snip.estimated_input_tokens > est_no_snip.estimated_input_tokens);
    }

    #[test]
    fn respects_scan_depth_cancellation_and_secret_file_guard() {
        let dir = test_tempdir();
        fs::create_dir_all(dir.path().join("sub").join("nested")).expect("create nested dirs");
        fs::write(dir.path().join("sub").join("nested").join("deep.txt"), "hi")
            .expect("write deep file");
        fs::write(dir.path().join("passwords.txt"), "secret=12345").expect("write secret file");

        let interner = ExtInterner::new();
        let cancel = AtomicBool::new(false);

        let cfg_top = ScanConfig {
            source_roots: vec![dir.path().to_path_buf()],
            max_depth: ScanDepth::TopLevelOnly,
            deep_summary: true,
            ..ScanConfig::default()
        };
        let snap_top = scan_for_organization(&cfg_top, &interner, &cancel).expect("scan succeeds");
        assert!(
            !snap_top
                .items
                .iter()
                .any(|item| item.rel_path.contains("deep.txt"))
        );
        let secret = snap_top
            .items
            .iter()
            .find(|item| item.rel_path == "passwords.txt")
            .expect("secret file entry present");
        assert_eq!(secret.local_summary, None);
        assert_eq!(snap_top.peeked_count, 0);

        let cancelled = AtomicBool::new(true);
        let err = scan_for_organization(&cfg_top, &interner, &cancelled)
            .expect_err("cancelled scan must return Err");
        assert!(matches!(err, AiError::Cancelled));
    }
}
