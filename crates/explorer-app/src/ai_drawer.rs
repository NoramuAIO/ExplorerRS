//! Interactive GPUI AI Organizer drawer, 2-step cloud privacy gate, Before/After review
//! tree, execution progress, and 1-click Undo history.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use explorer_ai::provider::{PromptPayload, build_prompt_payload};
use explorer_ai::{
    AiError, AiProvider, ApprovalSelection, ChunkedPlanner, ClaudeProvider, ConflictResolution,
    ExecProgress, ExecutionReport, GeminiProvider, OpenAiCompatProvider, OrganizationPlan,
    OrganizationPreset, PlanOp, PlanRequest, PlannerOptions, PromptItem, ProviderConfig,
    ProviderKind, SafetyPolicy, ScanConfig, ScanDepth, ScanSnapshot, TokenEstimate,
    TransactionStatus, TransactionSummary, UndoReport, Validated, estimate_tokens,
    redact_for_cloud,
};
use explorer_core::{AiLanguageMode, AppSettings, Locale, TextKey, tr};
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px, rgb,
};
use uuid::Uuid;

use crate::theme::FluentTheme;
use crate::ui_shared::{themed_inline_input, themed_input};

/// Lifecycle stage of the AI Organizer drawer.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum AiDrawerStage {
    /// Ready to configure and start a local directory scan.
    Idle,
    /// Local tiered directory scan in progress.
    Scanning,
    /// Mandatory 2-step privacy confirmation gate before dispatching to an AI provider.
    CloudPrivacyGate {
        /// Scanned directory snapshot.
        snapshot: ScanSnapshot,
        /// Estimated outbound token count.
        estimate: TokenEstimate,
        /// Whether bounded file snippets should be included in the prompt.
        include_snippets: bool,
    },
    /// Waiting for AI provider to return a proposed organization plan.
    Planning,
    /// User reviewing and customizing the validated Before/After organization plan.
    Reviewing(OrganizationPlan<Validated>),
    /// Executing the approved plan under a WAL transaction.
    Executing,
    /// Execution finished (or partially failed/cancelled).
    Done(ExecutionReport),
    /// An unrecoverable error occurred.
    Error(String),
}

/// UI-agnostic state machine and configuration for the AI Organizer drawer.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct AiDrawerState {
    /// Current workflow stage.
    pub stage: AiDrawerStage,
    /// Selected source root directories to scan.
    pub source_roots: Vec<PathBuf>,
    /// Explicitly allowed destination root directories.
    pub allowed_target_roots: Vec<PathBuf>,
    /// Directory recursion depth for scanning.
    pub scan_depth: ScanDepth,
    /// Selected organization preset.
    pub preset: OrganizationPreset,
    /// Whether ambiguous filenames may be renamed.
    pub allow_rename_ambiguous: bool,
    /// Whether Pass-2 bounded summaries are extracted for non-ambiguous files.
    pub deep_summary: bool,
    /// Folder naming language policy.
    pub language_mode: AiLanguageMode,
    /// Whether cloud-only (`OneDrive`) placeholders are excluded from scan & plan.
    pub exclude_cloud_placeholders: bool,
    /// Whether local providers can skip the privacy gate and auto-proceed to planning.
    pub auto_proceed_local: bool,
    /// Whether the outbound payload inspection modal is open.
    pub payload_preview_open: bool,
    /// User approval selection for the active `Reviewing` plan.
    pub approval: ApprovalSelection,
    /// Target directory currently being renamed inline in the Before/After tree.
    pub editing_category: Option<PathBuf>,
    /// Live execution progress for the progress bar.
    pub exec_progress: Option<ExecProgress>,
    /// Recent WAL transactions for the 1-click Undo history list.
    pub recent_transactions: Vec<TransactionSummary>,
    /// Most recent undo result banner, if any.
    pub last_undo_report: Option<UndoReport>,
    /// Cooperative cancellation flag shared with background scan/plan/exec workers.
    pub cancel_flag: Arc<AtomicBool>,
    /// Monotonic generation counter incremented on each new operation or cancellation.
    pub op_gen: u64,
    /// Snapshot held temporarily when a local provider auto-proceeds directly to `Planning`.
    pub pending_local_snapshot: Option<ScanSnapshot>,
    /// Whether an undo operation is currently executing in the background.
    pub undo_in_flight: bool,
    /// Number of `OneDrive` cloud-only placeholders observed during the latest scan.
    pub last_cloud_placeholder_count: usize,
}

impl Default for AiDrawerState {
    fn default() -> Self {
        Self {
            stage: AiDrawerStage::Idle,
            source_roots: Vec::new(),
            allowed_target_roots: Vec::new(),
            scan_depth: ScanDepth::Unlimited,
            preset: OrganizationPreset::GeneralCleanup,
            allow_rename_ambiguous: true,
            deep_summary: false,
            language_mode: AiLanguageMode::UiLanguage,
            exclude_cloud_placeholders: true,
            auto_proceed_local: true,
            payload_preview_open: false,
            approval: ApprovalSelection::default(),
            editing_category: None,
            exec_progress: None,
            recent_transactions: Vec::new(),
            last_undo_report: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            op_gen: 0,
            pending_local_snapshot: None,
            undo_in_flight: false,
            last_cloud_placeholder_count: 0,
        }
    }
}

impl AiDrawerState {
    /// Seeds AI preference toggles from persisted [`AppSettings`].
    pub fn seed_from_settings(&mut self, settings: &AppSettings) {
        self.allow_rename_ambiguous = settings.ai_rename_ambiguous;
        self.exclude_cloud_placeholders = settings.ai_exclude_cloud_placeholders;
        self.language_mode = settings.ai_language_mode;
    }

    /// Ensures `source_roots` and `allowed_target_roots` default to `active_dir` when empty.
    pub fn ensure_default_roots(&mut self, active_dir: Option<&Path>) {
        if self.source_roots.is_empty()
            && let Some(dir) = active_dir
        {
            self.source_roots.push(dir.to_path_buf());
        }
        if self.allowed_target_roots.is_empty() && !self.source_roots.is_empty() {
            self.allowed_target_roots.clone_from(&self.source_roots);
        }
    }

    /// Builds a [`ScanConfig`] from the current drawer controls.
    #[must_use]
    pub fn build_scan_config(&self) -> ScanConfig {
        ScanConfig {
            source_roots: self.source_roots.clone(),
            max_depth: self.scan_depth,
            deep_summary: self.deep_summary,
            exclude_cloud_placeholders: self.exclude_cloud_placeholders,
            max_peek_files: 200,
        }
    }

    /// Builds a [`SafetyPolicy`] from the current source and target roots and safety toggles.
    #[must_use]
    pub fn build_safety_policy(&self) -> SafetyPolicy {
        let targets = if self.allowed_target_roots.is_empty() {
            self.source_roots.clone()
        } else {
            self.allowed_target_roots.clone()
        };
        SafetyPolicy {
            source_roots: self.source_roots.clone(),
            allowed_target_roots: targets,
            allow_rename_ambiguous: self.allow_rename_ambiguous,
            exclude_cloud_placeholders: self.exclude_cloud_placeholders,
        }
    }

    /// Builds [`PlannerOptions`] from the current drawer controls and custom instruction.
    #[must_use]
    pub fn build_planner_options(
        &self,
        ui_locale: Locale,
        custom_instruction: Option<String>,
    ) -> PlannerOptions {
        PlannerOptions {
            ui_locale,
            language_mode: self.language_mode,
            preset: self.preset,
            custom_instruction: custom_instruction.filter(|s| !s.trim().is_empty()),
            allow_rename_ambiguous: self.allow_rename_ambiguous,
            existing_categories: Vec::new(),
        }
    }

    /// Transitions from `Scanning` after a local scan finishes.
    ///
    /// Cloud providers (`is_local == false`) **always** stop at [`AiDrawerStage::CloudPrivacyGate`]
    /// and never auto-dispatch outbound requests. Local providers (`is_local == true`) can
    /// auto-proceed directly to [`AiDrawerStage::Planning`] when `auto_proceed` is `true`.
    pub fn on_scan_complete(&mut self, snapshot: ScanSnapshot, is_local: bool, auto_proceed: bool) {
        self.payload_preview_open = false;
        self.last_cloud_placeholder_count = snapshot.cloud_placeholder_count;
        if is_local && auto_proceed {
            self.pending_local_snapshot = Some(snapshot);
            self.stage = AiDrawerStage::Planning;
        } else {
            let estimate = estimate_tokens(&snapshot, false);
            self.pending_local_snapshot = None;
            self.stage = AiDrawerStage::CloudPrivacyGate {
                snapshot,
                estimate,
                include_snippets: false,
            };
        }
    }

    /// Toggles `include_snippets` inside [`AiDrawerStage::CloudPrivacyGate`] and recomputes the
    /// token estimate.
    pub fn toggle_include_snippets(&mut self) {
        if let AiDrawerStage::CloudPrivacyGate {
            snapshot,
            estimate,
            include_snippets,
        } = &mut self.stage
        {
            *include_snippets = !*include_snippets;
            *estimate = estimate_tokens(snapshot, *include_snippets);
        }
    }

    /// Transitions to [`AiDrawerStage::Reviewing`] with all validated operations initially enabled.
    pub fn set_validated_plan(&mut self, plan: OrganizationPlan<Validated>) {
        let count = plan.ops().len();
        self.approval = ApprovalSelection {
            enabled_op_ids: (0..count).collect(),
            renamed_target_dirs: std::collections::HashMap::new(),
        };
        self.editing_category = None;
        self.payload_preview_open = false;
        self.stage = AiDrawerStage::Reviewing(plan);
    }

    /// Toggles all operation indices belonging to a category in `approval.enabled_op_ids`.
    ///
    /// If every index in `op_indices` is currently enabled, all are disabled; otherwise all are
    /// enabled.
    pub fn toggle_category_ops(&mut self, op_indices: &[usize]) {
        let all_enabled = !op_indices.is_empty()
            && op_indices
                .iter()
                .all(|idx| self.approval.enabled_op_ids.contains(idx));
        if all_enabled {
            for idx in op_indices {
                self.approval.enabled_op_ids.remove(idx);
            }
        } else {
            for &idx in op_indices {
                self.approval.enabled_op_ids.insert(idx);
            }
        }
    }

    /// Toggles a single operation index in `approval.enabled_op_ids`.
    pub fn toggle_op(&mut self, op_index: usize) {
        if !self.approval.enabled_op_ids.remove(&op_index) {
            self.approval.enabled_op_ids.insert(op_index);
        }
    }

    /// Records a user-edited destination folder name for `old_dir`.
    pub fn rename_target_dir(&mut self, old_dir: PathBuf, new_name: &str) {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(parent) = old_dir.parent() {
            let new_dir = parent.join(trimmed);
            if new_dir == old_dir {
                self.approval.renamed_target_dirs.remove(&old_dir);
            } else {
                self.approval.renamed_target_dirs.insert(old_dir, new_dir);
            }
        }
    }

    /// Resets the workflow stage back to [`AiDrawerStage::Idle`].
    pub fn reset_to_idle(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.op_gen = self.op_gen.wrapping_add(1);
        self.stage = AiDrawerStage::Idle;
        self.payload_preview_open = false;
        self.editing_category = None;
        self.exec_progress = None;
        self.pending_local_snapshot = None;
        self.last_cloud_placeholder_count = 0;
    }

    /// Returns deduplicated directories affected by the current source and target roots so open
    /// explorer tabs can be soft-refreshed after execution or Undo.
    #[must_use]
    pub fn affected_directories(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for p in self
            .source_roots
            .iter()
            .chain(self.allowed_target_roots.iter())
        {
            if !dirs.contains(p) {
                dirs.push(p.clone());
            }
        }
        dirs
    }
}

/// Builds a concrete [`AiProvider`] implementation from `config` and an optional vault API key.
///
/// # Errors
///
/// Returns [`AiError`] if a cloud provider is missing its required API key or URL construction
/// fails.
pub fn build_provider(
    config: &ProviderConfig,
    api_key: Option<String>,
) -> Result<Box<dyn AiProvider>, AiError> {
    match config.kind {
        ProviderKind::OpenAiCompat => Ok(Box::new(OpenAiCompatProvider::new(
            config.clone(),
            api_key,
        )?)),
        ProviderKind::Gemini => {
            let key = api_key.unwrap_or_default();
            Ok(Box::new(GeminiProvider::new(config.clone(), key)?))
        }
        ProviderKind::Claude => {
            let key = api_key.unwrap_or_default();
            Ok(Box::new(ClaudeProvider::new(config.clone(), key)?))
        }
    }
}

/// Runs [`ChunkedPlanner::plan_snapshot`] and validates the resulting plan against `policy`.
///
/// # Errors
///
/// Propagates [`AiError`] from planning or [`PlanValidationError`](explorer_ai::PlanValidationError)
/// from deterministic safety validation.
pub fn plan_and_validate(
    provider: &dyn AiProvider,
    snapshot: &ScanSnapshot,
    opts: &PlannerOptions,
    policy: &SafetyPolicy,
    include_snippets: bool,
    cancel: &AtomicBool,
) -> Result<OrganizationPlan<Validated>, AiError> {
    let draft = ChunkedPlanner::plan_snapshot(provider, snapshot, opts, include_snippets, cancel)?;
    Ok(draft.validate(snapshot, policy)?)
}

/// Builds the redacted outbound [`PromptPayload`] preview for `snapshot` without sending any
/// network request.
#[must_use]
pub fn preview_outbound_payload(
    snapshot: &ScanSnapshot,
    opts: &PlannerOptions,
    include_snippets: bool,
    is_local: bool,
) -> PromptPayload {
    let prompt_items = snapshot
        .items
        .iter()
        .map(|item| {
            let snippet = if include_snippets {
                item.local_summary.as_deref().map(|raw| {
                    if is_local {
                        raw.to_owned()
                    } else {
                        redact_for_cloud(raw).into_owned()
                    }
                })
            } else {
                None
            };
            PromptItem {
                root_index: item.root_index,
                rel_path: item.rel_path.clone(),
                is_dir: item.is_dir,
                is_atomic_unit: item.is_atomic_unit,
                is_ambiguous: item.is_ambiguous,
                size: item.size,
                snippet,
            }
        })
        .collect();
    let req = PlanRequest {
        snapshot_items: prompt_items,
        ui_locale: opts.ui_locale,
        language_mode: opts.language_mode,
        preset: opts.preset,
        custom_instruction: opts.custom_instruction.clone(),
        allow_rename_ambiguous: opts.allow_rename_ambiguous,
        existing_categories: opts.existing_categories.clone(),
    };
    build_prompt_payload(&req, is_local)
}

/// Parameterless GPUI UI callback.
pub type UiAction = Box<dyn Fn(&mut Window, &mut App)>;
/// Typed GPUI UI callback.
pub type UiCallback<T> = Box<dyn Fn(T, &mut Window, &mut App)>;

/// Callback bundle connecting [`render_ai_drawer`] to `ExplorerWindow`.
#[allow(clippy::struct_field_names)]
pub struct AiDrawerCallbacks {
    /// Start local tiered scan.
    pub on_start_scan: UiAction,
    /// Cancel active scan, planning, or execution.
    pub on_cancel: UiAction,
    /// Add active tab folder to `source_roots`.
    pub on_add_current_folder: UiAction,
    /// Remove a folder from `source_roots` by index.
    pub on_remove_source_root: UiCallback<usize>,
    /// Add active tab folder to `allowed_target_roots`.
    pub on_add_current_target_root: UiAction,
    /// Remove a folder from `allowed_target_roots` by index.
    pub on_remove_target_root: UiCallback<usize>,
    /// Reset `allowed_target_roots` to match `source_roots`.
    pub on_reset_target_roots: UiAction,
    /// Update `scan_depth`.
    pub on_set_scan_depth: UiCallback<ScanDepth>,
    /// Update `preset`.
    pub on_set_preset: UiCallback<OrganizationPreset>,
    /// Toggle `allow_rename_ambiguous`.
    pub on_toggle_rename_ambiguous: UiAction,
    /// Toggle `deep_summary`.
    pub on_toggle_deep_summary: UiAction,
    /// Update `language_mode`.
    pub on_set_language_mode: UiCallback<AiLanguageMode>,
    /// Toggle `exclude_cloud_placeholders`.
    pub on_toggle_exclude_cloud: UiAction,
    /// Toggle `include_snippets` in `CloudPrivacyGate`.
    pub on_toggle_include_snippets: UiAction,
    /// Open outbound payload preview modal.
    pub on_open_payload_preview: UiAction,
    /// Proceed from `CloudPrivacyGate` to AI planning.
    pub on_proceed_to_plan: UiAction,
    /// Toggle all operations in a category.
    pub on_toggle_category: UiCallback<Vec<usize>>,
    /// Toggle a single operation by index.
    pub on_toggle_op: UiCallback<usize>,
    /// Begin editing a target category folder name.
    pub on_begin_edit_category: UiCallback<PathBuf>,
    /// Commit the edited target category folder name.
    pub on_commit_edit_category: UiCallback<PathBuf>,
    /// Cancel editing a target category folder name.
    pub on_cancel_edit_category: UiAction,
    /// Approve and execute the reviewed plan.
    pub on_apply_plan: UiAction,
    /// Trigger 1-click WAL Undo for `tx_id`.
    pub on_undo_tx: UiCallback<Uuid>,
    /// Reset back to `Idle`.
    pub on_reset_idle: UiAction,
}

/// Renders the right-hand Fluent AI Organizer drawer.
pub fn render_ai_drawer(
    state: &AiDrawerState,
    provider_label: &str,
    instruction_input: &Entity<InputState>,
    category_rename_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    cb: AiDrawerCallbacks,
) -> AnyElement {
    let header = div()
        .w_full()
        .px(px(14.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(rgb(theme.text_primary))
                        .child(tr(locale, TextKey::AiOrganizer)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(provider_label.to_owned()),
                ),
        )
        .when(state.source_roots.len() > 1, |el| {
            el.child(
                div()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(theme.selection_bg())
                    .text_xs()
                    .text_color(rgb(theme.accent))
                    .child(tr(locale, TextKey::AiScopeMultiFolder)),
            )
        });

    let body = match &state.stage {
        AiDrawerStage::Idle => render_idle_stage(state, instruction_input, theme, locale, cb),
        AiDrawerStage::Scanning => render_busy_stage(
            tr(locale, TextKey::AiScanning),
            None,
            theme,
            locale,
            cb.on_cancel,
        ),
        AiDrawerStage::CloudPrivacyGate {
            snapshot,
            estimate,
            include_snippets,
        } => render_privacy_gate_stage(snapshot, *estimate, *include_snippets, theme, locale, cb),
        AiDrawerStage::Planning => render_busy_stage(
            tr(locale, TextKey::AiPlanning),
            None,
            theme,
            locale,
            cb.on_cancel,
        ),
        AiDrawerStage::Reviewing(plan) => {
            render_review_stage(state, plan, category_rename_input, theme, locale, cb)
        }
        AiDrawerStage::Executing => render_busy_stage(
            tr(locale, TextKey::AiExecuting),
            state.exec_progress.as_ref(),
            theme,
            locale,
            cb.on_cancel,
        ),
        AiDrawerStage::Done(report) => {
            render_done_stage(report, state.undo_in_flight, theme, locale, cb)
        }
        AiDrawerStage::Error(msg) => render_error_stage(msg, theme, locale, cb.on_reset_idle),
    };

    div()
        .w(px(350.0))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .bg(theme.bg_chrome())
        .border_l_1()
        .border_color(rgb(theme.border))
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
}

/// Renders the outbound cloud payload inspection modal when open.
#[expect(clippy::too_many_lines, reason = "GPUI payload preview modal layout")]
pub fn render_payload_preview_modal(
    state: &AiDrawerState,
    opts: &PlannerOptions,
    is_local: bool,
    theme: FluentTheme,
    locale: Locale,
    on_close: UiAction,
) -> Option<AnyElement> {
    if !state.payload_preview_open {
        return None;
    }
    let AiDrawerStage::CloudPrivacyGate {
        snapshot,
        include_snippets,
        ..
    } = &state.stage
    else {
        return None;
    };

    let payload = preview_outbound_payload(snapshot, opts, *include_snippets, is_local);
    let total_items = payload.items.len();
    let mut rows = div().flex().flex_col().gap(px(6.0));
    rows = rows.child(
        div()
            .p(px(8.0))
            .rounded(px(4.0))
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(rgb(theme.text_muted))
                    .child(tr(locale, TextKey::AiSystemInstruction)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_primary))
                    .child(payload.system_instruction.clone()),
            ),
    );
    if total_items > 120 {
        rows = rows.child(
            div()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(4.0))
                .bg(theme.selection_bg())
                .text_xs()
                .text_color(rgb(theme.accent))
                .child(format!(
                    "{}: 120 / {total_items}",
                    tr(locale, TextKey::AiPayloadTruncated)
                )),
        );
    }
    for item in payload.items.iter().take(120) {
        let mut card = div()
            .p(px(8.0))
            .rounded(px(4.0))
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(rgb(theme.text_primary))
                    .child(item.rel_path.to_string()),
            );
        if let Some(snippet) = &item.snippet {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(snippet.clone()),
            );
        }
        rows = rows.child(card);
    }

    let on_close = Rc::new(on_close);
    let on_close_bg = Rc::clone(&on_close);
    let on_close_bg_r = Rc::clone(&on_close);

    Some(
        gpui_kit::deferred(
            div()
                .id("ai-payload-preview-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .bg(gpui_kit::rgba(0x0000_0088))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
                    on_close_bg(window, cx);
                })
                .on_mouse_down(gpui_kit::MouseButton::Right, move |_, window, cx| {
                    on_close_bg_r(window, cx);
                })
                .child(
                    div()
                        .id("ai-payload-preview-dialog")
                        .w(px(560.0))
                        .max_h(px(520.0))
                        .p(px(16.0))
                        .rounded(px(8.0))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(gpui_kit::MouseButton::Right, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .text_color(rgb(theme.text_primary))
                                        .child(tr(locale, TextKey::AiPayloadPreviewTitle)),
                                )
                                .child(
                                    pill_btn(
                                        "ai-payload-close",
                                        tr(locale, TextKey::AiClose),
                                        false,
                                        theme,
                                    )
                                    .on_click(move |_, window, cx| on_close(window, cx)),
                                ),
                        )
                        .child(
                            div()
                                .id("ai-payload-scroll")
                                .flex_1()
                                .overflow_y_scroll()
                                .child(rows),
                        ),
                ),
        )
        .into_any_element(),
    )
}

#[expect(clippy::too_many_lines, reason = "GPUI idle configuration form layout")]
fn render_idle_stage(
    state: &AiDrawerState,
    instruction_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    cb: AiDrawerCallbacks,
) -> AnyElement {
    let mut col = div()
        .id("ai-idle-scroll")
        .flex_1()
        .p(px(12.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(10.0));

    if let Some(undo) = &state.last_undo_report {
        col = col.child(
            div()
                .p(px(8.0))
                .rounded(px(6.0))
                .bg(theme.selection_bg())
                .border_1()
                .border_color(rgb(theme.accent))
                .text_xs()
                .text_color(rgb(theme.text_primary))
                .child(format!(
                    "{}: {} ({} {})",
                    tr(locale, TextKey::AiUndo),
                    undo.restored_moves,
                    undo.removed_dirs,
                    tr(locale, TextKey::AiDirsCount),
                )),
        );
    }

    // Source roots section
    let on_add_src = cb.on_add_current_folder;
    let on_rem_src = Rc::new(cb.on_remove_source_root);
    let mut src_list = div().flex().flex_col().gap(px(4.0));
    for (idx, root) in state.source_roots.iter().enumerate() {
        let on_rem = Rc::clone(&on_rem_src);
        let can_remove = state.source_roots.len() > 1;
        src_list = src_list.child(
            div()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(4.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_primary))
                        .overflow_hidden()
                        .child(root.display().to_string()),
                )
                .when(can_remove, |el| {
                    el.child(
                        div()
                            .id(("ai-rem-src", idx))
                            .px(px(4.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .child("×")
                            .on_click(move |_, window, cx| on_rem(idx, window, cx)),
                    )
                }),
        );
    }

    col = col.child(
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_label(
                        tr(locale, TextKey::AiScopeCurrentFolder),
                        theme,
                    ))
                    .child(
                        pill_btn(
                            "ai-add-src-root",
                            tr(locale, TextKey::AiAddCurrentFolder),
                            false,
                            theme,
                        )
                        .on_click(move |_, window, cx| on_add_src(window, cx)),
                    ),
            )
            .child(src_list),
    );

    // Allowed target roots section
    let on_add_tgt = cb.on_add_current_target_root;
    let on_rem_tgt = Rc::new(cb.on_remove_target_root);
    let on_reset_tgt = cb.on_reset_target_roots;
    let mut tgt_list = div().flex().flex_col().gap(px(4.0));
    for (idx, root) in state.allowed_target_roots.iter().enumerate() {
        let on_rem = Rc::clone(&on_rem_tgt);
        let can_remove = state.allowed_target_roots.len() > 1;
        tgt_list = tgt_list.child(
            div()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(4.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_primary))
                        .overflow_hidden()
                        .child(root.display().to_string()),
                )
                .when(can_remove, |el| {
                    el.child(
                        div()
                            .id(("ai-rem-tgt", idx))
                            .px(px(4.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .child("×")
                            .on_click(move |_, window, cx| on_rem(idx, window, cx)),
                    )
                }),
        );
    }

    col = col.child(
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_label(tr(locale, TextKey::AiTargetFolders), theme))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(4.0))
                            .child(
                                pill_btn("ai-add-tgt-root", "+", false, theme)
                                    .on_click(move |_, window, cx| on_add_tgt(window, cx)),
                            )
                            .child(
                                pill_btn(
                                    "ai-reset-tgt-root",
                                    tr(locale, TextKey::AiResetTargets),
                                    false,
                                    theme,
                                )
                                .on_click(move |_, window, cx| on_reset_tgt(window, cx)),
                            ),
                    ),
            )
            .child(tgt_list),
    );

    // Scan depth selector
    let on_depth = Rc::new(cb.on_set_scan_depth);
    let d1 = Rc::clone(&on_depth);
    let d2 = Rc::clone(&on_depth);
    let d3 = Rc::clone(&on_depth);
    col = col.child(
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(section_label(tr(locale, TextKey::AiScanDepth), theme))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(4.0))
                    .child(
                        pill_btn(
                            "ai-depth-top",
                            tr(locale, TextKey::AiDepthTop),
                            state.scan_depth == ScanDepth::TopLevelOnly,
                            theme,
                        )
                        .on_click(move |_, w, cx| d1(ScanDepth::TopLevelOnly, w, cx)),
                    )
                    .child(
                        pill_btn(
                            "ai-depth-2",
                            tr(locale, TextKey::AiDepthTwo),
                            state.scan_depth == ScanDepth::Levels(2),
                            theme,
                        )
                        .on_click(move |_, w, cx| d2(ScanDepth::Levels(2), w, cx)),
                    )
                    .child(
                        pill_btn(
                            "ai-depth-all",
                            tr(locale, TextKey::AiDepthUnlimited),
                            state.scan_depth == ScanDepth::Unlimited,
                            theme,
                        )
                        .on_click(move |_, w, cx| d3(ScanDepth::Unlimited, w, cx)),
                    ),
            ),
    );

    // Preset selector
    let on_preset = Rc::new(cb.on_set_preset);
    let p1 = Rc::clone(&on_preset);
    let p2 = Rc::clone(&on_preset);
    let p3 = Rc::clone(&on_preset);
    let p4 = Rc::clone(&on_preset);
    col = col.child(
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(section_label(tr(locale, TextKey::AiPreset), theme))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(4.0))
                    .child(
                        pill_btn(
                            "ai-preset-gen",
                            tr(locale, TextKey::AiPresetGeneral),
                            state.preset == OrganizationPreset::GeneralCleanup,
                            theme,
                        )
                        .on_click(move |_, w, cx| p1(OrganizationPreset::GeneralCleanup, w, cx)),
                    )
                    .child(
                        pill_btn(
                            "ai-preset-dl",
                            tr(locale, TextKey::AiPresetDownloads),
                            state.preset == OrganizationPreset::DownloadsOrganizer,
                            theme,
                        )
                        .on_click(move |_, w, cx| {
                            p2(OrganizationPreset::DownloadsOrganizer, w, cx);
                        }),
                    )
                    .child(
                        pill_btn(
                            "ai-preset-dev",
                            tr(locale, TextKey::AiPresetDeveloper),
                            state.preset == OrganizationPreset::DeveloperWorkspace,
                            theme,
                        )
                        .on_click(move |_, w, cx| {
                            p3(OrganizationPreset::DeveloperWorkspace, w, cx);
                        }),
                    )
                    .child(
                        pill_btn(
                            "ai-preset-media",
                            tr(locale, TextKey::AiPresetMedia),
                            state.preset == OrganizationPreset::MediaAndDocs,
                            theme,
                        )
                        .on_click(move |_, w, cx| p4(OrganizationPreset::MediaAndDocs, w, cx)),
                    ),
            ),
    );

    // Folder language policy
    let on_lang = Rc::new(cb.on_set_language_mode);
    let l1 = Rc::clone(&on_lang);
    let l2 = Rc::clone(&on_lang);
    col = col.child(
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(section_label(
                tr(locale, TextKey::AiFolderLanguageLabel),
                theme,
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(4.0))
                    .child(
                        pill_btn(
                            "ai-lang-ui",
                            tr(locale, TextKey::AiLanguageUi),
                            state.language_mode == AiLanguageMode::UiLanguage,
                            theme,
                        )
                        .on_click(move |_, w, cx| l1(AiLanguageMode::UiLanguage, w, cx)),
                    )
                    .child(
                        pill_btn(
                            "ai-lang-existing",
                            tr(locale, TextKey::AiLanguageExistingFolder),
                            state.language_mode == AiLanguageMode::ExistingFolderLanguage,
                            theme,
                        )
                        .on_click(move |_, w, cx| {
                            l2(AiLanguageMode::ExistingFolderLanguage, w, cx);
                        }),
                    ),
            ),
    );

    // Checkboxes
    let on_rename = cb.on_toggle_rename_ambiguous;
    let on_deep = cb.on_toggle_deep_summary;
    let on_cloud = cb.on_toggle_exclude_cloud;
    col = col
        .child(checkbox_row(
            "ai-chk-rename",
            tr(locale, TextKey::AiRenameAmbiguous),
            state.allow_rename_ambiguous,
            theme,
            on_rename,
        ))
        .child(checkbox_row(
            "ai-chk-deep",
            tr(locale, TextKey::AiDeepSummary),
            state.deep_summary,
            theme,
            on_deep,
        ))
        .child(checkbox_row(
            "ai-chk-cloud",
            tr(locale, TextKey::AiExcludeCloudPlaceholders),
            state.exclude_cloud_placeholders,
            theme,
            on_cloud,
        ));

    // Optional instruction input
    col = col.child(
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(section_label(
                tr(locale, TextKey::AiInstructionPlaceholder),
                theme,
            ))
            .child(themed_input(instruction_input, theme, true)),
    );

    // Scan button
    let on_scan = cb.on_start_scan;
    let can_scan = !state.source_roots.is_empty();
    col = col.child(
        primary_btn(
            "ai-btn-scan",
            tr(locale, TextKey::AiScanFolder),
            can_scan,
            theme,
        )
        .when(can_scan, |el| el.on_click(move |_, w, cx| on_scan(w, cx))),
    );

    // 1-click Undo History list
    let on_undo = Rc::new(cb.on_undo_tx);
    let mut history_col = div()
        .mt(px(8.0))
        .pt(px(8.0))
        .border_t_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(section_label(tr(locale, TextKey::AiRecentHistory), theme));

    let completed_txs: Vec<&TransactionSummary> = state
        .recent_transactions
        .iter()
        .filter(|tx| tx.status == TransactionStatus::Completed)
        .take(5)
        .collect();

    if completed_txs.is_empty() {
        history_col = history_col.child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .child(tr(locale, TextKey::AiNoHistory)),
        );
    } else {
        for (idx, tx) in completed_txs.into_iter().enumerate() {
            let tx_id = tx.tx_id;
            let on_u = Rc::clone(&on_undo);
            history_col = history_col.child(
                div()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(4.0))
                    .bg(rgb(theme.surface))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_primary))
                            .child(format!(
                                "{} {}",
                                tx.committed_moves,
                                tr(locale, TextKey::AiMovesCount)
                            )),
                    )
                    .child(
                        pill_btn(
                            ("ai-undo-tx", idx),
                            tr(locale, TextKey::AiUndo),
                            false,
                            theme,
                        )
                        .when(!state.undo_in_flight, |el| {
                            el.on_click(move |_, w, cx| on_u(tx_id, w, cx))
                        }),
                    ),
            );
        }
    }

    col.child(history_col).into_any_element()
}

fn render_busy_stage(
    label: &str,
    progress: Option<&ExecProgress>,
    theme: FluentTheme,
    locale: Locale,
    on_cancel: UiAction,
) -> AnyElement {
    let mut col = div()
        .flex_1()
        .p(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .text_sm()
                .font_semibold()
                .text_color(rgb(theme.text_primary))
                .child(label.to_owned()),
        );

    if let Some(prog) = progress {
        let total = prog.total_ops.max(1);
        #[allow(clippy::cast_precision_loss)]
        let pct = ((prog.op_index + 1).min(total) as f32 / total as f32).clamp(0.0, 1.0);
        col = col
            .child(
                div()
                    .w_full()
                    .h(px(6.0))
                    .rounded(px(3.0))
                    .bg(rgb(theme.surface))
                    .overflow_hidden()
                    .child(div().h_full().w(px(320.0 * pct)).bg(rgb(theme.accent))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(format!(
                        "{}/{} — {}",
                        prog.op_index + 1,
                        prog.total_ops,
                        prog.current_path.display()
                    )),
            );
    }

    col.child(
        pill_btn("ai-btn-cancel", tr(locale, TextKey::AiCancel), false, theme)
            .on_click(move |_, w, cx| on_cancel(w, cx)),
    )
    .into_any_element()
}

fn render_privacy_gate_stage(
    snapshot: &ScanSnapshot,
    estimate: TokenEstimate,
    include_snippets: bool,
    theme: FluentTheme,
    locale: Locale,
    cb: AiDrawerCallbacks,
) -> AnyElement {
    let on_snippets = cb.on_toggle_include_snippets;
    let on_inspect = cb.on_open_payload_preview;
    let on_proceed = cb.on_proceed_to_plan;
    let on_cancel = cb.on_reset_idle;

    div()
        .id("ai-privacy-scroll")
        .flex_1()
        .p(px(12.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .p(px(10.0))
                .rounded(px(6.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.accent))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(rgb(theme.text_primary))
                        .child(tr(locale, TextKey::AiPrivacyGateTitle)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(format!(
                            "{}: {} | {}: {} | {}: ~{} tok",
                            tr(locale, TextKey::AiItemsCount),
                            estimate.item_count,
                            tr(locale, TextKey::AiSnippetsCount),
                            estimate.snippet_count,
                            tr(locale, TextKey::AiEstimatedTokens),
                            estimate.estimated_input_tokens
                        )),
                ),
        )
        .when(snapshot.cloud_placeholder_count > 0, |el| {
            el.child(cloud_placeholder_banner(
                snapshot.cloud_placeholder_count,
                theme,
                locale,
            ))
        })
        .child(checkbox_row(
            "ai-chk-include-snippets",
            tr(locale, TextKey::AiIncludeSnippets),
            include_snippets,
            theme,
            on_snippets,
        ))
        .child(
            pill_btn(
                "ai-btn-inspect-payload",
                tr(locale, TextKey::AiInspectPayload),
                false,
                theme,
            )
            .on_click(move |_, w, cx| on_inspect(w, cx)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .child(
                    primary_btn(
                        "ai-btn-proceed-plan",
                        tr(locale, TextKey::AiProceedToPlan),
                        true,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_proceed(w, cx)),
                )
                .child(
                    pill_btn(
                        "ai-btn-gate-cancel",
                        tr(locale, TextKey::AiCancel),
                        false,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_cancel(w, cx)),
                ),
        )
        .into_any_element()
}

#[expect(clippy::too_many_lines, reason = "GPUI Before/After plan review tree")]
fn render_review_stage(
    state: &AiDrawerState,
    plan: &OrganizationPlan<Validated>,
    category_rename_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    cb: AiDrawerCallbacks,
) -> AnyElement {
    let mut grouped: BTreeMap<PathBuf, Vec<(usize, &PlanOp)>> = BTreeMap::new();
    for (idx, op) in plan.ops().iter().enumerate() {
        let cat_dir = match op {
            PlanOp::CreateDir { path } => path.clone(),
            PlanOp::Move { dst, .. } | PlanOp::MoveAndRename { dst, .. } => {
                dst.parent().map_or_else(|| dst.clone(), Path::to_path_buf)
            }
        };
        grouped.entry(cat_dir).or_default().push((idx, op));
    }

    let on_toggle_cat = Rc::new(cb.on_toggle_category);
    let on_toggle_item = Rc::new(cb.on_toggle_op);
    let on_begin_edit = Rc::new(cb.on_begin_edit_category);
    let on_commit_edit = Rc::new(cb.on_commit_edit_category);
    let on_cancel_edit = Rc::new(cb.on_cancel_edit_category);

    let mut tree = div()
        .id("ai-review-scroll")
        .flex_1()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(8.0));

    for (cat_idx, (cat_dir, items)) in grouped.into_iter().enumerate() {
        let op_indices: Vec<usize> = items.iter().map(|(i, _)| *i).collect();
        let all_checked = !op_indices.is_empty()
            && op_indices
                .iter()
                .all(|i| state.approval.enabled_op_ids.contains(i));
        let display_dir = state
            .approval
            .renamed_target_dirs
            .get(&cat_dir)
            .unwrap_or(&cat_dir);
        let folder_name = display_dir.file_name().map_or_else(
            || display_dir.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );

        let is_editing = state.editing_category.as_ref() == Some(&cat_dir);
        let on_cat = Rc::clone(&on_toggle_cat);
        let indices_for_cb = op_indices;

        let mut cat_header = div()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(4.0))
            .bg(rgb(theme.surface))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .id(("ai-cat-chk", cat_idx))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(checkbox_box(all_checked, theme))
                    .when(!is_editing, |el| {
                        el.child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(rgb(theme.text_primary))
                                .child(folder_name),
                        )
                    })
                    .on_click(move |_, w, cx| on_cat(indices_for_cb.clone(), w, cx)),
            );

        if is_editing {
            let dir_commit = cat_dir.clone();
            let on_c = Rc::clone(&on_commit_edit);
            let on_x = Rc::clone(&on_cancel_edit);
            cat_header = cat_header
                .child(
                    div()
                        .flex_1()
                        .child(themed_inline_input(category_rename_input, theme)),
                )
                .child(
                    pill_btn(("ai-cat-ok", cat_idx), "✓", true, theme)
                        .on_click(move |_, w, cx| on_c(dir_commit.clone(), w, cx)),
                )
                .child(
                    pill_btn(("ai-cat-no", cat_idx), "×", false, theme)
                        .on_click(move |_, w, cx| on_x(w, cx)),
                );
        } else {
            let dir_edit = cat_dir.clone();
            let on_e = Rc::clone(&on_begin_edit);
            cat_header = cat_header.child(
                div()
                    .id(("ai-cat-edit", cat_idx))
                    .cursor_pointer()
                    .px(px(4.0))
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child("✎")
                    .on_click(move |_, w, cx| on_e(dir_edit.clone(), w, cx)),
            );
        }

        let mut cat_card = div()
            .p(px(6.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(cat_header);

        for (op_idx, op) in items {
            let checked = state.approval.enabled_op_ids.contains(&op_idx);
            let on_i = Rc::clone(&on_toggle_item);
            let (label, rename_badge, reason) = match op {
                PlanOp::Move { src, reason, .. } => {
                    let name = src.file_name().map_or_else(
                        || src.display().to_string(),
                        |n| n.to_string_lossy().into_owned(),
                    );
                    (name, None, reason.as_str())
                }
                PlanOp::MoveAndRename {
                    src, dst, reason, ..
                } => {
                    let old_name = src.file_name().map_or_else(
                        || src.display().to_string(),
                        |n| n.to_string_lossy().into_owned(),
                    );
                    let new_name = dst.file_name().map_or_else(
                        || dst.display().to_string(),
                        |n| n.to_string_lossy().into_owned(),
                    );
                    (
                        old_name.clone(),
                        Some(format!("{old_name} → {new_name}")),
                        reason.as_str(),
                    )
                }
                PlanOp::CreateDir { .. } => continue,
            };

            let conflict_badge = match plan.resolutions().get(op_idx) {
                Some(ConflictResolution::AutoRenamed { .. }) => {
                    Some(tr(locale, TextKey::AiAutoRenamed))
                }
                Some(ConflictResolution::SkippedExisting) => {
                    Some(tr(locale, TextKey::AiSkippedExisting))
                }
                Some(ConflictResolution::None) | None => None,
            };

            let mut item_row = div()
                .id(("ai-op-row", op_idx))
                .px(px(6.0))
                .py(px(3.0))
                .cursor_pointer()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(checkbox_box(checked, theme))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme.text_primary))
                                .overflow_hidden()
                                .child(label),
                        ),
                )
                .on_click(move |_, w, cx| on_i(op_idx, w, cx));

            if let Some(badge) = rename_badge {
                item_row = item_row.child(
                    div()
                        .ml(px(20.0))
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(theme.selection_bg())
                        .text_xs()
                        .text_color(rgb(theme.accent))
                        .child(badge),
                );
            }

            if let Some(c_badge) = conflict_badge {
                item_row = item_row.child(
                    div()
                        .ml(px(20.0))
                        .px(px(4.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(rgb(theme.surface))
                        .border_1()
                        .border_color(rgb(theme.accent))
                        .text_xs()
                        .text_color(rgb(theme.accent))
                        .child(c_badge),
                );
            }

            if !reason.trim().is_empty() {
                item_row = item_row.child(
                    div()
                        .ml(px(20.0))
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(reason.to_owned()),
                );
            }

            cat_card = cat_card.child(item_row);
        }

        tree = tree.child(cat_card);
    }

    let on_apply = cb.on_apply_plan;
    let on_cancel = cb.on_reset_idle;
    let has_enabled = !state.approval.enabled_op_ids.is_empty();

    div()
        .flex_1()
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .overflow_hidden()
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(rgb(theme.text_muted))
                .child(tr(locale, TextKey::AiProposedPlan)),
        )
        .when(state.last_cloud_placeholder_count > 0, |el| {
            el.child(cloud_placeholder_banner(
                state.last_cloud_placeholder_count,
                theme,
                locale,
            ))
        })
        .when(!plan.summary().is_empty(), |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(plan.summary().to_owned()),
            )
        })
        .child(tree)
        .child(
            div()
                .pt(px(6.0))
                .border_t_1()
                .border_color(rgb(theme.border))
                .flex()
                .flex_row()
                .gap(px(6.0))
                .child(
                    primary_btn(
                        "ai-btn-apply",
                        tr(locale, TextKey::AiApplyPlan),
                        has_enabled,
                        theme,
                    )
                    .when(has_enabled, |el| {
                        el.on_click(move |_, w, cx| on_apply(w, cx))
                    }),
                )
                .child(
                    pill_btn(
                        "ai-btn-review-cancel",
                        tr(locale, TextKey::AiCancel),
                        false,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_cancel(w, cx)),
                ),
        )
        .into_any_element()
}

#[expect(
    clippy::too_many_lines,
    reason = "GPUI execution report summary and failed operations list"
)]
fn render_done_stage(
    report: &ExecutionReport,
    undo_in_flight: bool,
    theme: FluentTheme,
    locale: Locale,
    cb: AiDrawerCallbacks,
) -> AnyElement {
    let tx_id = report.tx_id;
    let on_undo = cb.on_undo_tx;
    let on_reset = cb.on_reset_idle;

    div()
        .flex_1()
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .p(px(10.0))
                .rounded(px(6.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(rgb(theme.text_primary))
                        .child(tr(locale, TextKey::AiDoneTitle)),
                )
                .when(report.cancelled, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(rgb(theme.accent))
                            .child(tr(locale, TextKey::AiCancelled)),
                    )
                })
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(format!(
                            "{}: {}",
                            tr(locale, TextKey::AiCreatedDirs),
                            report.created_dirs
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(format!(
                            "{}: {}",
                            tr(locale, TextKey::AiCommittedMoves),
                            report.committed_moves
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(format!(
                            "{}: {}",
                            tr(locale, TextKey::AiFailedOps),
                            report.failed_ops.len()
                        )),
                ),
        )
        .when(!report.failed_ops.is_empty(), |el| {
            let mut list = div()
                .id("ai-done-failed-scroll")
                .max_h(px(140.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(4.0));
            for fail in &report.failed_ops {
                list = list.child(
                    div()
                        .p(px(6.0))
                        .rounded(px(4.0))
                        .bg(rgb(theme.surface))
                        .border_1()
                        .border_color(rgb(0x00D1_3438))
                        .text_xs()
                        .text_color(rgb(theme.text_primary))
                        .child(format!("{}: {}", fail.src.display(), fail.error)),
                );
            }
            el.child(list)
        })
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .when(report.committed_moves > 0, |el| {
                    el.child(
                        pill_btn(
                            "ai-btn-done-undo",
                            tr(locale, TextKey::AiUndo),
                            false,
                            theme,
                        )
                        .when(!undo_in_flight, |el| {
                            el.on_click(move |_, w, cx| on_undo(tx_id, w, cx))
                        }),
                    )
                })
                .child(
                    primary_btn(
                        "ai-btn-done-new",
                        tr(locale, TextKey::AiNewScan),
                        true,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_reset(w, cx)),
                ),
        )
        .into_any_element()
}

fn render_error_stage(
    msg: &str,
    theme: FluentTheme,
    locale: Locale,
    on_reset: UiAction,
) -> AnyElement {
    div()
        .flex_1()
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .p(px(10.0))
                .rounded(px(6.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(0x00D1_3438))
                .text_xs()
                .text_color(rgb(theme.text_primary))
                .child(msg.to_owned()),
        )
        .child(
            primary_btn(
                "ai-btn-err-reset",
                tr(locale, TextKey::AiNewScan),
                true,
                theme,
            )
            .on_click(move |_, w, cx| on_reset(w, cx)),
        )
        .into_any_element()
}

fn cloud_placeholder_banner(count: usize, theme: FluentTheme, locale: Locale) -> gpui_kit::Div {
    div()
        .p(px(8.0))
        .rounded(px(4.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.accent))
        .text_xs()
        .text_color(rgb(theme.accent))
        .child(format!(
            "{} ({count})",
            tr(locale, TextKey::AiCloudPlaceholderWarning)
        ))
}

fn section_label(text: &str, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .text_xs()
        .font_semibold()
        .text_color(rgb(theme.text_muted))
        .child(text.to_owned())
}

fn checkbox_box(checked: bool, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .w(px(14.0))
        .h(px(14.0))
        .rounded(px(3.0))
        .border_1()
        .border_color(rgb(if checked { theme.accent } else { theme.border }))
        .bg(rgb(if checked { theme.accent } else { theme.surface }))
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(rgb(0x00FF_FFFF))
        .when(checked, |el| el.child("✓"))
}

fn checkbox_row(
    id: &'static str,
    label: &str,
    checked: bool,
    theme: FluentTheme,
    on_click: UiAction,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(checkbox_box(checked, theme))
        .child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_primary))
                .child(label.to_owned()),
        )
        .on_click(move |_, w, cx| on_click(w, cx))
}

fn pill_btn(
    id: impl Into<gpui_kit::ElementId>,
    label: &str,
    active: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .border_1()
        .border_color(rgb(if active { theme.accent } else { theme.border }))
        .bg(if active {
            theme.selection_bg()
        } else {
            rgb(theme.surface)
        })
        .text_xs()
        .text_color(rgb(theme.text_primary))
        .child(label.to_owned())
}

fn primary_btn(
    id: impl Into<gpui_kit::ElementId>,
    label: &str,
    enabled: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(4.0))
        .when(enabled, gpui_kit::Styled::cursor_pointer)
        .bg(rgb(if enabled { theme.accent } else { theme.surface }))
        .text_xs()
        .font_semibold()
        .text_color(rgb(if enabled {
            0x00FF_FFFF
        } else {
            theme.text_muted
        }))
        .flex()
        .items_center()
        .justify_center()
        .child(label.to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use compact_str::CompactString;
    use explorer_ai::{ScanSnapshot, ScannedItem};

    use super::{AiDrawerStage, AiDrawerState};

    fn sample_snapshot() -> ScanSnapshot {
        ScanSnapshot {
            roots: vec![PathBuf::from(r"C:\Test")],
            items: vec![ScannedItem {
                rel_path: CompactString::from("report.pdf"),
                root_index: 0,
                is_dir: false,
                is_atomic_unit: false,
                atomic_kind: None,
                is_cloud_placeholder: false,
                is_ambiguous: false,
                size: 1024,
                modified_ns: 0,
                local_summary: None,
            }],
            cloud_placeholder_count: 0,
            peeked_count: 0,
            skipped_forbidden: 0,
        }
    }

    #[test]
    fn cloud_provider_stops_at_privacy_gate_after_scan() {
        let mut state = AiDrawerState {
            stage: AiDrawerStage::Scanning,
            ..AiDrawerState::default()
        };
        state.on_scan_complete(sample_snapshot(), false, true);
        assert!(matches!(
            state.stage,
            AiDrawerStage::CloudPrivacyGate {
                include_snippets: false,
                ..
            }
        ));
    }

    #[test]
    fn local_provider_can_auto_proceed_to_planning() {
        let mut state = AiDrawerState {
            stage: AiDrawerStage::Scanning,
            ..AiDrawerState::default()
        };
        state.on_scan_complete(sample_snapshot(), true, true);
        assert!(matches!(state.stage, AiDrawerStage::Planning));
    }

    #[test]
    fn toggling_category_checkbox_updates_approval_selection() {
        let mut state = AiDrawerState::default();
        state.approval.enabled_op_ids.insert(0);
        state.approval.enabled_op_ids.insert(1);
        state.approval.enabled_op_ids.insert(2);

        state.toggle_category_ops(&[0, 1]);
        assert!(!state.approval.enabled_op_ids.contains(&0));
        assert!(!state.approval.enabled_op_ids.contains(&1));
        assert!(state.approval.enabled_op_ids.contains(&2));

        state.toggle_category_ops(&[0, 1]);
        assert!(state.approval.enabled_op_ids.contains(&0));
        assert!(state.approval.enabled_op_ids.contains(&1));
    }

    #[test]
    fn reset_to_idle_sets_cancel_and_bumps_op_gen() {
        use std::sync::atomic::Ordering;

        let mut state = AiDrawerState {
            stage: AiDrawerStage::Scanning,
            ..AiDrawerState::default()
        };
        let prev_gen = state.op_gen;
        let flag = std::sync::Arc::clone(&state.cancel_flag);
        assert!(!flag.load(Ordering::Acquire));

        state.reset_to_idle();

        assert!(matches!(state.stage, AiDrawerStage::Idle));
        assert!(flag.load(Ordering::Acquire));
        assert_eq!(state.op_gen, prev_gen.wrapping_add(1));
    }
}
