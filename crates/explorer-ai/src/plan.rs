//! Type-State organization plan lifecycle, deterministic `SafetyPolicy` validation,
//! collision resolution, and WAL-backed execution.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::marker::PhantomData;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::Sender;
use explorer_fs::canonicalize_win32;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ambiguity::is_ambiguous_filename;
use crate::error::{AiError, PlanValidationError};
use crate::guard::{is_forbidden_system_path, is_secret_file};
use crate::journal::{JournalStore, create_dir_all_tracked, move_path_safe};
use crate::scanner::{ScanSnapshot, ScannedItem};

/// Allowed v1 AI organization operations (no deletions or dissolving existing folders).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanOp {
    /// Create a new target directory.
    CreateDir {
        /// Directory path to create.
        path: PathBuf,
    },
    /// Move an existing file or directory without renaming it.
    Move {
        /// Source path.
        src: PathBuf,
        /// Destination path.
        dst: PathBuf,
        /// Human-readable reason for the move.
        reason: String,
    },
    /// Move and rename an ambiguous file.
    MoveAndRename {
        /// Source path.
        src: PathBuf,
        /// Destination path including the proposed filename.
        dst: PathBuf,
        /// Human-readable reason for the move and rename.
        reason: String,
    },
}

/// Resolution outcome recorded by [`OrganizationPlan<Draft>::validate`] for each operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictResolution {
    /// No destination collision was detected.
    None,
    /// Destination collided with an existing file or earlier planned target and was renamed.
    AutoRenamed {
        /// Original proposed destination path.
        original_dst: PathBuf,
        /// Non-colliding destination path chosen deterministically.
        resolved_dst: PathBuf,
    },
    /// Operation was skipped because an identical or conflicting target already existed.
    SkippedExisting,
}

/// Deterministic safety policy enforced before any AI plan can be approved or executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyPolicy {
    /// Allowed source root directories.
    pub source_roots: Vec<PathBuf>,
    /// Allowed destination root directories.
    pub allowed_target_roots: Vec<PathBuf>,
    /// Whether `MoveAndRename` is permitted for ambiguous filenames.
    pub allow_rename_ambiguous: bool,
    /// Whether cloud-only placeholders (`OneDrive` Files On-Demand) must be rejected.
    pub exclude_cloud_placeholders: bool,
}

/// User approval selection transitioning a [`Validated`] plan into [`Approved`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApprovalSelection {
    /// Zero-based indices of validated operations approved for execution.
    pub enabled_op_ids: HashSet<usize>,
    /// Optional user-edited target directory remappings (`old_dir -> new_dir`).
    pub renamed_target_dirs: HashMap<PathBuf, PathBuf>,
}

/// Type-state marker for an unvalidated draft organization plan.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Draft;

/// Type-state marker for a plan that has passed [`SafetyPolicy`] validation.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Validated;

/// Type-state marker for a validated plan approved by the user for execution.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Approved;

/// Progress update emitted during [`OrganizationPlan<Approved>::execute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecProgress {
    /// Active WAL transaction identifier.
    pub tx_id: Uuid,
    /// Zero-based index of the operation currently being processed.
    pub op_index: usize,
    /// Total number of operations in the approved plan.
    pub total_ops: usize,
    /// Primary path currently being processed.
    pub current_path: PathBuf,
}

/// Details of a single operation that failed during plan execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedOp {
    /// Index of the operation in the approved plan.
    pub op_index: usize,
    /// Source path that could not be moved.
    pub src: PathBuf,
    /// Destination path.
    pub dst: PathBuf,
    /// Human-readable error message.
    pub error: String,
}

/// Summary returned after executing an [`OrganizationPlan<Approved>`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionReport {
    /// WAL transaction identifier recorded in [`JournalStore`].
    pub tx_id: Uuid,
    /// Number of directories created during execution.
    pub created_dirs: usize,
    /// Number of move/rename operations committed successfully.
    pub committed_moves: usize,
    /// Operations that failed (for example due to a locked file) without aborting the plan.
    pub failed_ops: Vec<FailedOp>,
    /// Whether execution stopped early because the cancellation flag was set.
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidatedContext {
    allowed_target_roots: Vec<PathBuf>,
    atomic_units: Vec<PathBuf>,
}

/// AI folder organization plan parameterized by its compile-time lifecycle state
/// (`Draft` -> `Validated` -> `Approved`).
///
/// Unvalidated [`Draft`] plans cannot be executed at compile time:
///
/// ```compile_fail
/// use std::sync::atomic::AtomicBool;
/// use explorer_ai::{JournalStore, OrganizationPlan};
///
/// let plan = OrganizationPlan::new(Vec::new());
/// let store = JournalStore::new(std::path::PathBuf::from("."), 20);
/// let cancel = AtomicBool::new(false);
/// let _ = plan.execute(&store, &cancel, None);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationPlan<State = Draft> {
    ops: Vec<PlanOp>,
    resolutions: Vec<ConflictResolution>,
    summary: String,
    validated_ctx: Option<ValidatedContext>,
    _state: PhantomData<State>,
}

impl<State> OrganizationPlan<State> {
    /// Returns the operations in this plan.
    #[must_use]
    pub fn ops(&self) -> &[PlanOp] {
        &self.ops
    }

    /// Returns the per-operation conflict resolutions recorded during validation.
    #[must_use]
    pub fn resolutions(&self) -> &[ConflictResolution] {
        &self.resolutions
    }

    /// Returns the optional human-readable plan summary.
    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }
}

impl OrganizationPlan<Draft> {
    /// Creates a new unvalidated [`Draft`] plan from a list of proposed operations.
    #[must_use]
    pub fn new(ops: Vec<PlanOp>) -> Self {
        Self {
            ops,
            resolutions: Vec::new(),
            summary: String::new(),
            validated_ctx: None,
            _state: PhantomData,
        }
    }

    /// Creates a new unvalidated [`Draft`] plan with a human-readable summary.
    #[must_use]
    pub fn with_summary(ops: Vec<PlanOp>, summary: impl Into<String>) -> Self {
        Self {
            ops,
            resolutions: Vec::new(),
            summary: summary.into(),
            validated_ctx: None,
            _state: PhantomData,
        }
    }

    /// Validates every operation against `snapshot` and `policy`, downgrades disallowed renames,
    /// and resolves destination collisions deterministically.
    ///
    /// # Errors
    ///
    /// Returns [`PlanValidationError`] if any operation violates system path, secret file,
    /// atomic unit, source/target root, cloud placeholder, or circular-move invariants.
    pub fn validate(
        self,
        snapshot: &ScanSnapshot,
        policy: &SafetyPolicy,
    ) -> Result<OrganizationPlan<Validated>, PlanValidationError> {
        let mut ctx = ValidationContext::new(snapshot, policy)?;
        let mut validated_ops = Vec::with_capacity(self.ops.len());
        let mut resolutions = Vec::with_capacity(self.ops.len());

        for op in self.ops {
            let (validated_op, resolution) = match op {
                PlanOp::CreateDir { path } => ctx.validate_create_dir(&path)?,
                PlanOp::Move { src, dst, reason } => {
                    ctx.validate_move(&src, &dst, reason, false)?
                }
                PlanOp::MoveAndRename { src, dst, reason } => {
                    ctx.validate_move(&src, &dst, reason, true)?
                }
            };
            validated_ops.push(validated_op);
            resolutions.push(resolution);
        }

        Ok(OrganizationPlan {
            ops: validated_ops,
            resolutions,
            summary: self.summary,
            validated_ctx: Some(ValidatedContext {
                allowed_target_roots: ctx.allowed_target_roots,
                atomic_units: ctx.atomic_units,
            }),
            _state: PhantomData,
        })
    }
}

impl OrganizationPlan<Validated> {
    /// Applies the user's [`ApprovalSelection`] (filtering enabled operation IDs and remapping
    /// any renamed target directories) to produce an [`Approved`] plan ready for execution.
    ///
    /// # Errors
    ///
    /// Returns [`AiError::Validation`] if a user-remapped target directory escapes
    /// `allowed_target_roots`, targets a forbidden system path, secret file, or atomic unit,
    /// or creates a circular move.
    pub fn approve(
        self,
        selection: &ApprovalSelection,
    ) -> Result<OrganizationPlan<Approved>, AiError> {
        let mut approved_ops = Vec::new();
        let mut approved_resolutions = Vec::new();
        let mut reserved_targets = HashSet::new();

        let normalized_remaps = normalize_remap_entries(&selection.renamed_target_dirs)?;
        let has_remaps = !normalized_remaps.is_empty();
        let ctx = self.validated_ctx.as_ref();

        for (idx, (op, resolution)) in self.ops.into_iter().zip(self.resolutions).enumerate() {
            if !selection.enabled_op_ids.contains(&idx) {
                continue;
            }

            if !has_remaps {
                approved_ops.push(op);
                approved_resolutions.push(resolution);
                continue;
            }

            let (remapped_op, remapped_resolution) = remap_op_target(
                op,
                resolution,
                &normalized_remaps,
                ctx,
                &mut reserved_targets,
            )?;
            approved_ops.push(remapped_op);
            approved_resolutions.push(remapped_resolution);
        }

        Ok(OrganizationPlan {
            ops: approved_ops,
            resolutions: approved_resolutions,
            summary: self.summary,
            validated_ctx: None,
            _state: PhantomData,
        })
    }
}

impl OrganizationPlan<Approved> {
    /// Executes all approved operations sequentially under a crash-safe WAL journal.
    ///
    /// Locked or inaccessible files are recorded in [`ExecutionReport::failed_ops`] without
    /// aborting the remaining operations.
    ///
    /// # Errors
    ///
    /// Returns [`AiError::Io`] or [`AiError::Json`] if creating or syncing the WAL journal fails.
    pub fn execute(
        self,
        store: &JournalStore,
        cancel: &AtomicBool,
        progress_tx: Option<&Sender<ExecProgress>>,
    ) -> Result<ExecutionReport, AiError> {
        let mut writer = store.begin_transaction()?;
        let tx_id = writer.tx_id();
        let total_ops = self.ops.len();

        let mut created_dirs = 0usize;
        let mut committed_moves = 0usize;
        let mut failed_ops = Vec::new();
        let mut cancelled = false;

        for (op_index, op) in self.ops.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }

            let current_path = match &op {
                PlanOp::CreateDir { path } => path.clone(),
                PlanOp::Move { src, .. } | PlanOp::MoveAndRename { src, .. } => src.clone(),
            };
            if let Some(tx) = progress_tx {
                let _ = tx.send(ExecProgress {
                    tx_id,
                    op_index,
                    total_ops,
                    current_path,
                });
            }

            match op {
                PlanOp::CreateDir { path } => {
                    created_dirs += create_dir_all_tracked(&path, &mut writer)?;
                }
                PlanOp::Move { src, dst, .. } | PlanOp::MoveAndRename { src, dst, .. } => {
                    if let Some(parent) = dst.parent()
                        && !parent.exists()
                    {
                        created_dirs += create_dir_all_tracked(parent, &mut writer)?;
                    }

                    writer.record_intent(op_index, &src, &dst)?;
                    match move_path_safe(&src, &dst) {
                        Ok(()) => {
                            writer.record_committed(op_index, &src, &dst)?;
                            committed_moves += 1;
                        }
                        Err(err) => {
                            let message = err.to_string();
                            writer.record_failed(op_index, &src, &dst, &message)?;
                            failed_ops.push(FailedOp {
                                op_index,
                                src,
                                dst,
                                error: message,
                            });
                        }
                    }
                }
            }
        }

        writer.finish(created_dirs, committed_moves, failed_ops.len(), cancelled)?;
        store.prune_old_journals()?;

        Ok(ExecutionReport {
            tx_id,
            created_dirs,
            committed_moves,
            failed_ops,
            cancelled,
        })
    }
}

struct ValidationContext<'a> {
    source_roots: Vec<PathBuf>,
    allowed_target_roots: Vec<PathBuf>,
    atomic_units: Vec<PathBuf>,
    snapshot_items: HashMap<String, &'a ScannedItem>,
    seen_sources: HashSet<String>,
    reserved_targets: HashSet<String>,
    policy: &'a SafetyPolicy,
}

impl<'a> ValidationContext<'a> {
    fn new(
        snapshot: &'a ScanSnapshot,
        policy: &'a SafetyPolicy,
    ) -> Result<Self, PlanValidationError> {
        let source_roots = policy
            .source_roots
            .iter()
            .map(|root| resolve_with_canonical_ancestor(root))
            .collect::<Result<Vec<_>, _>>()?;
        let allowed_target_roots = policy
            .allowed_target_roots
            .iter()
            .map(|root| resolve_with_canonical_ancestor(root))
            .collect::<Result<Vec<_>, _>>()?;

        let mut canonical_snap_roots = Vec::with_capacity(snapshot.roots.len());
        for root in &snapshot.roots {
            canonical_snap_roots.push(resolve_with_canonical_ancestor(root)?);
        }

        let mut atomic_units = Vec::new();
        let mut snapshot_items = HashMap::with_capacity(snapshot.items.len());

        for item in &snapshot.items {
            if let Some(root) = canonical_snap_roots.get(item.root_index) {
                let full_path = join_rel_path(root, item.rel_path.as_str());
                if item.is_atomic_unit {
                    atomic_units.push(full_path.clone());
                }
                snapshot_items.insert(path_key(&full_path), item);
            }
        }

        Ok(Self {
            source_roots,
            allowed_target_roots,
            atomic_units,
            snapshot_items,
            seen_sources: HashSet::new(),
            reserved_targets: HashSet::new(),
            policy,
        })
    }

    fn validate_create_dir(
        &self,
        path: &Path,
    ) -> Result<(PlanOp, ConflictResolution), PlanValidationError> {
        let resolved = resolve_with_canonical_ancestor(path)?;
        if is_forbidden_system_path(&resolved) {
            return Err(PlanValidationError::ForbiddenSystemPath(
                resolved.display().to_string(),
            ));
        }
        if !is_under_any_root(&resolved, &self.allowed_target_roots) {
            return Err(PlanValidationError::TargetOutsideAllowedRoots(
                path.display().to_string(),
            ));
        }
        if self.is_inside_atomic_unit(&resolved) {
            return Err(PlanValidationError::AtomicUnitViolation(
                resolved.display().to_string(),
            ));
        }

        Ok((
            PlanOp::CreateDir { path: resolved },
            ConflictResolution::None,
        ))
    }

    fn validate_move(
        &mut self,
        src: &Path,
        dst: &Path,
        reason: String,
        is_rename_op: bool,
    ) -> Result<(PlanOp, ConflictResolution), PlanValidationError> {
        let resolved_src = resolve_with_canonical_ancestor(src)?;
        let resolved_dst = resolve_with_canonical_ancestor(dst)?;

        self.check_source_safety(&resolved_src, src)?;
        self.check_target_safety(&resolved_src, &resolved_dst, dst)?;

        let src_key = path_key(&resolved_src);
        if !self.seen_sources.insert(src_key.clone()) {
            return Err(PlanValidationError::DuplicateSource(
                resolved_src.display().to_string(),
            ));
        }

        let item = self.snapshot_items.get(&src_key).copied();
        let is_dir = item.map_or_else(|| resolved_src.is_dir(), |snap_item| snap_item.is_dir);
        let effective_rename = if is_rename_op && !is_dir {
            let is_ambiguous = item.map_or_else(
                || {
                    resolved_src
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(is_ambiguous_filename)
                },
                |snap_item| snap_item.is_ambiguous,
            );
            self.policy.allow_rename_ambiguous && is_ambiguous
        } else {
            false
        };

        let target_before_collision = if is_rename_op && !effective_rename {
            let Some(src_name) = resolved_src.file_name() else {
                return Err(PlanValidationError::InvalidPath(
                    resolved_src.display().to_string(),
                ));
            };
            match resolved_dst.parent() {
                Some(parent) => parent.join(src_name),
                None => {
                    return Err(PlanValidationError::InvalidPath(
                        resolved_dst.display().to_string(),
                    ));
                }
            }
        } else {
            resolved_dst
        };

        let (final_dst, resolution) =
            resolve_collision(&mut self.reserved_targets, target_before_collision);

        let op = if effective_rename {
            PlanOp::MoveAndRename {
                src: resolved_src,
                dst: final_dst,
                reason,
            }
        } else {
            PlanOp::Move {
                src: resolved_src,
                dst: final_dst,
                reason,
            }
        };

        Ok((op, resolution))
    }

    fn check_source_safety(
        &self,
        resolved_src: &Path,
        raw_src: &Path,
    ) -> Result<(), PlanValidationError> {
        if is_forbidden_system_path(resolved_src) {
            return Err(PlanValidationError::ForbiddenSystemPath(
                resolved_src.display().to_string(),
            ));
        }
        if is_secret_file(resolved_src) {
            return Err(PlanValidationError::SecretFileViolation(
                resolved_src.display().to_string(),
            ));
        }
        if !is_under_any_root(resolved_src, &self.source_roots) {
            return Err(PlanValidationError::SourceOutsideAllowedRoots(
                raw_src.display().to_string(),
            ));
        }
        if self.is_strictly_inside_atomic_unit(resolved_src) {
            return Err(PlanValidationError::AtomicUnitViolation(
                resolved_src.display().to_string(),
            ));
        }
        if self.policy.exclude_cloud_placeholders {
            let key = path_key(resolved_src);
            if self
                .snapshot_items
                .get(&key)
                .is_some_and(|item| item.is_cloud_placeholder)
            {
                return Err(PlanValidationError::CloudPlaceholderViolation(
                    resolved_src.display().to_string(),
                ));
            }
        }
        Ok(())
    }

    fn check_target_safety(
        &self,
        resolved_src: &Path,
        resolved_dst: &Path,
        raw_dst: &Path,
    ) -> Result<(), PlanValidationError> {
        if is_forbidden_system_path(resolved_dst) {
            return Err(PlanValidationError::ForbiddenSystemPath(
                resolved_dst.display().to_string(),
            ));
        }
        if is_secret_file(resolved_dst) {
            return Err(PlanValidationError::SecretFileViolation(
                resolved_dst.display().to_string(),
            ));
        }
        if !is_under_any_root(resolved_dst, &self.allowed_target_roots) {
            return Err(PlanValidationError::TargetOutsideAllowedRoots(
                raw_dst.display().to_string(),
            ));
        }
        if self.is_inside_atomic_unit(resolved_dst) {
            return Err(PlanValidationError::AtomicUnitViolation(
                resolved_dst.display().to_string(),
            ));
        }
        if resolved_dst == resolved_src || resolved_dst.starts_with(resolved_src) {
            return Err(PlanValidationError::CircularMove {
                src: resolved_src.to_path_buf(),
                dst: resolved_dst.to_path_buf(),
            });
        }
        Ok(())
    }

    fn is_strictly_inside_atomic_unit(&self, path: &Path) -> bool {
        self.atomic_units
            .iter()
            .any(|unit| path != unit && path.starts_with(unit))
    }

    fn is_inside_atomic_unit(&self, path: &Path) -> bool {
        self.atomic_units.iter().any(|unit| path.starts_with(unit))
    }
}

fn normalize_remap_entries(
    renamed_target_dirs: &HashMap<PathBuf, PathBuf>,
) -> Result<Vec<(PathBuf, PathBuf)>, AiError> {
    let mut entries = Vec::with_capacity(renamed_target_dirs.len());
    for (old_dir, new_dir) in renamed_target_dirs {
        let resolved_old = resolve_with_canonical_ancestor(old_dir).map_err(AiError::Validation)?;
        let resolved_new = resolve_with_canonical_ancestor(new_dir).map_err(AiError::Validation)?;
        entries.push((resolved_old, resolved_new));
    }
    // Longest prefix first for deterministic nested directory remapping.
    entries.sort_by_key(|a| std::cmp::Reverse(a.0.components().count()));
    Ok(entries)
}

fn remap_op_target(
    op: PlanOp,
    original_resolution: ConflictResolution,
    renamed_target_dirs: &[(PathBuf, PathBuf)],
    ctx: Option<&ValidatedContext>,
    reserved_targets: &mut HashSet<String>,
) -> Result<(PlanOp, ConflictResolution), AiError> {
    match op {
        PlanOp::CreateDir { path } => {
            let (remapped, _) = remap_path(&path, renamed_target_dirs);
            let resolved =
                resolve_with_canonical_ancestor(&remapped).map_err(AiError::Validation)?;
            validate_remapped_target(&resolved, &remapped, ctx)?;
            Ok((PlanOp::CreateDir { path: resolved }, original_resolution))
        }
        PlanOp::Move { src, dst, reason } => {
            let (final_dst, resolution) = resolve_remapped_move_dst(
                &src,
                &dst,
                original_resolution,
                renamed_target_dirs,
                ctx,
                reserved_targets,
            )?;
            Ok((
                PlanOp::Move {
                    src,
                    dst: final_dst,
                    reason,
                },
                resolution,
            ))
        }
        PlanOp::MoveAndRename { src, dst, reason } => {
            let (final_dst, resolution) = resolve_remapped_move_dst(
                &src,
                &dst,
                original_resolution,
                renamed_target_dirs,
                ctx,
                reserved_targets,
            )?;
            Ok((
                PlanOp::MoveAndRename {
                    src,
                    dst: final_dst,
                    reason,
                },
                resolution,
            ))
        }
    }
}

fn resolve_remapped_move_dst(
    src: &Path,
    dst: &Path,
    original_resolution: ConflictResolution,
    renamed_target_dirs: &[(PathBuf, PathBuf)],
    ctx: Option<&ValidatedContext>,
    reserved_targets: &mut HashSet<String>,
) -> Result<(PathBuf, ConflictResolution), AiError> {
    let (remapped, was_remapped) = remap_path(dst, renamed_target_dirs);
    let resolved_dst = resolve_with_canonical_ancestor(&remapped).map_err(AiError::Validation)?;
    validate_remapped_target(&resolved_dst, &remapped, ctx)?;

    if resolved_dst == src || resolved_dst.starts_with(src) {
        return Err(AiError::Validation(PlanValidationError::CircularMove {
            src: src.to_path_buf(),
            dst: resolved_dst,
        }));
    }

    let (final_dst, new_resolution) = resolve_collision(reserved_targets, resolved_dst);
    let final_resolution = if !was_remapped && new_resolution == ConflictResolution::None {
        original_resolution
    } else {
        new_resolution
    };
    Ok((final_dst, final_resolution))
}

fn validate_remapped_target(
    resolved_dst: &Path,
    raw_dst: &Path,
    ctx: Option<&ValidatedContext>,
) -> Result<(), AiError> {
    if is_forbidden_system_path(resolved_dst) {
        return Err(AiError::Validation(
            PlanValidationError::ForbiddenSystemPath(resolved_dst.display().to_string()),
        ));
    }
    if is_secret_file(resolved_dst) {
        return Err(AiError::Validation(
            PlanValidationError::SecretFileViolation(resolved_dst.display().to_string()),
        ));
    }
    if let Some(validated_ctx) = ctx {
        if !is_under_any_root(resolved_dst, &validated_ctx.allowed_target_roots) {
            return Err(AiError::Validation(
                PlanValidationError::TargetOutsideAllowedRoots(raw_dst.display().to_string()),
            ));
        }
        if validated_ctx
            .atomic_units
            .iter()
            .any(|unit| resolved_dst.starts_with(unit))
        {
            return Err(AiError::Validation(
                PlanValidationError::AtomicUnitViolation(resolved_dst.display().to_string()),
            ));
        }
    }
    Ok(())
}

fn remap_path(path: &Path, renamed_target_dirs: &[(PathBuf, PathBuf)]) -> (PathBuf, bool) {
    for (old_dir, new_dir) in renamed_target_dirs {
        if let Ok(rel) = path.strip_prefix(old_dir) {
            let remapped = if rel.as_os_str().is_empty() {
                new_dir.clone()
            } else {
                new_dir.join(rel)
            };
            return (remapped, true);
        }
    }
    (path.to_path_buf(), false)
}

fn resolve_collision(
    reserved: &mut HashSet<String>,
    proposed_dst: PathBuf,
) -> (PathBuf, ConflictResolution) {
    let key = path_key(&proposed_dst);
    if !reserved.contains(&key) && !path_exists_on_disk(&proposed_dst) {
        reserved.insert(key);
        return (proposed_dst, ConflictResolution::None);
    }

    let parent = proposed_dst.parent().unwrap_or_else(|| Path::new(""));
    let stem = proposed_dst
        .file_stem()
        .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    let ext = proposed_dst
        .extension()
        .map(|e| e.to_string_lossy().into_owned());

    let mut counter = 2usize;
    loop {
        let candidate_name = match &ext {
            Some(extension) if !extension.is_empty() => format!("{stem} ({counter}).{extension}"),
            _ => format!("{stem} ({counter})"),
        };
        let candidate = parent.join(candidate_name);
        let candidate_key = path_key(&candidate);
        if !reserved.contains(&candidate_key) && !path_exists_on_disk(&candidate) {
            reserved.insert(candidate_key);
            return (
                candidate.clone(),
                ConflictResolution::AutoRenamed {
                    original_dst: proposed_dst,
                    resolved_dst: candidate,
                },
            );
        }
        counter += 1;
    }
}

fn path_exists_on_disk(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn resolve_with_canonical_ancestor(path: &Path) -> Result<PathBuf, PlanValidationError> {
    if path.as_os_str().is_empty() {
        return Err(PlanValidationError::InvalidPath(String::new()));
    }

    let normalized = normalize_lexical(path);
    if !normalized.is_absolute() {
        return Ok(normalized);
    }

    let mut tail: Vec<OsString> = Vec::new();
    let mut current = normalized.as_path();

    loop {
        if current.exists() {
            let canonical = canonicalize_win32(current)
                .map_err(|err| PlanValidationError::InvalidPath(err.to_string()))?;
            let mut result = canonical;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return Ok(result);
        }

        let Some(name) = current.file_name() else {
            return Ok(normalized);
        };
        tail.push(name.to_os_string());
        match current.parent() {
            Some(parent) => current = parent,
            None => return Ok(normalized),
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut prefix: Option<OsString> = None;
    let mut has_root = false;
    let mut parts: Vec<OsString> = Vec::new();

    for component in path.components() {
        match component {
            Component::Prefix(p) => prefix = Some(p.as_os_str().to_os_string()),
            Component::RootDir => has_root = true,
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(last) = parts.last()
                    && last != ".."
                {
                    parts.pop();
                    continue;
                }
                if !has_root && prefix.is_none() {
                    parts.push(OsString::from(".."));
                }
            }
            Component::Normal(seg) => parts.push(seg.to_os_string()),
        }
    }

    let mut out = PathBuf::new();
    if let Some(p) = prefix {
        out.push(p);
    }
    if has_root {
        out.push(Component::RootDir.as_os_str());
    }
    for part in parts {
        out.push(part);
    }
    out
}

fn join_rel_path(root: &Path, rel_path: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for segment in rel_path.split(['/', '\\']).filter(|s| !s.is_empty()) {
        out.push(segment);
    }
    out
}

fn is_under_any_root(path: &Path, roots: &[PathBuf]) -> bool {
    path.is_absolute() && roots.iter().any(|root| path.starts_with(root))
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_ascii_lowercase()
}
