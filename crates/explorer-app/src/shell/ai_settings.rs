//! AI Organizer workflow orchestration, crash recovery banner, and 3-tab Fluent 2 Settings modal
//! (General & Default File Explorer registration, Customizable Keyboard Shortcuts, AI Providers).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::unbounded;
use explorer_ai::{
    OrganizationPreset, ProviderConfig, ProviderKind, ScanDepth, ScanSnapshot,
    scan_for_organization,
};
use explorer_core::{
    AiLanguageMode, TextKey, ThemePreference, default_settings_path, detect_system_locale,
    save_settings_atomic, tr,
};
use explorer_fs::{
    Location, is_default_file_explorer, open_windows_default_apps_settings,
    restore_windows_default_explorer, set_as_default_file_explorer,
};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px, rgb,
};
use uuid::Uuid;

use crate::ai_drawer::{
    AiDrawerCallbacks, AiDrawerStage, build_provider, plan_and_validate, render_ai_drawer,
    render_payload_preview_modal,
};
use crate::settings_modal::{
    ProviderProfileStore, SettingsModalCallbacks, default_providers_path, key_event_to_shortcut,
    read_provider_api_key, render_settings_modal, save_provider_profiles_atomic,
};
use crate::theme::FluentTheme;
use crate::win32_chrome::apply_mica_alt_to_window;

use super::{ExplorerWindow, reload_all_keybindings};

impl ExplorerWindow {
    pub(super) fn active_provider_config(&self) -> ProviderConfig {
        let mut cfg = self
            .provider_store
            .active_profile()
            .cloned()
            .unwrap_or_else(|| ProviderProfileStore::default().profiles[0].clone());
        cfg.is_local = cfg.kind == ProviderKind::OpenAiCompat && cfg.is_local;
        cfg
    }

    pub(super) fn current_fs_dir(&self) -> Option<PathBuf> {
        match self.active_location()? {
            Location::Fs(p) => Some(p),
            Location::ThisPc
            | Location::Linux
            | Location::NetworkLocations
            | Location::ZipArchive { .. }
            | Location::Shell { .. }
            | Location::Remote { .. } => None,
        }
    }

    pub(super) fn render_crash_recovery_banner(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        let first_tx = self.incomplete_txs.first()?;
        if self.dismissed_recovery_banner {
            return None;
        }
        let tx_id = first_tx.tx_id;
        let e_undo = entity.clone();
        let e_dismiss = entity.clone();
        Some(
            div()
                .w_full()
                .px(px(12.0))
                .py(px(6.0))
                .bg(self.theme.selection_bg())
                .border_b_1()
                .border_color(rgb(self.theme.accent))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(rgb(self.theme.text_primary))
                        .child(format!(
                            "⚠ {} ({} {})",
                            tr(self.locale, TextKey::AiIncompleteRecoveryBanner),
                            first_tx.committed_moves,
                            tr(self.locale, TextKey::AiMovesCount),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("recovery-banner-undo")
                                .px(px(10.0))
                                .py(px(3.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(rgb(self.theme.accent))
                                .text_xs()
                                .font_semibold()
                                .text_color(rgb(0x00FF_FFFF))
                                .child(tr(self.locale, TextKey::AiUndo))
                                .on_click(move |_, window, cx| {
                                    e_undo.update(cx, |this, cx| {
                                        this.undo_ai_transaction(tx_id, window, cx);
                                    });
                                }),
                        )
                        .child(
                            div()
                                .id("recovery-banner-dismiss")
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .bg(rgb(self.theme.surface))
                                .border_1()
                                .border_color(rgb(self.theme.border))
                                .text_xs()
                                .text_color(rgb(self.theme.text_primary))
                                .child(tr(self.locale, TextKey::AiDismiss))
                                .on_click(move |_, _, cx| {
                                    e_dismiss.update(cx, |this, cx| {
                                        this.dismissed_recovery_banner = true;
                                        cx.notify();
                                    });
                                }),
                        ),
                )
                .into_any_element(),
        )
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Wires GPUI callbacks for AI Organizer drawer controls"
    )]
    pub(super) fn build_ai_drawer(&self, entity: &Entity<Self>) -> AnyElement {
        let provider = self.active_provider_config();
        let provider_label = format!("{} · {}", provider.id, provider.model);

        let e_scan = entity.clone();
        let e_cancel = entity.clone();
        let e_add_src = entity.clone();
        let e_rem_src = entity.clone();
        let e_add_tgt = entity.clone();
        let e_rem_tgt = entity.clone();
        let e_reset_tgt = entity.clone();
        let e_depth = entity.clone();
        let e_preset = entity.clone();
        let e_rename = entity.clone();
        let e_deep = entity.clone();
        let e_lang = entity.clone();
        let e_cloud = entity.clone();
        let e_snippets = entity.clone();
        let e_open_preview = entity.clone();
        let e_proceed = entity.clone();
        let e_toggle_cat = entity.clone();
        let e_toggle_op = entity.clone();
        let e_begin_edit = entity.clone();
        let e_commit_edit = entity.clone();
        let e_cancel_edit = entity.clone();
        let e_apply = entity.clone();
        let e_undo = entity.clone();
        let e_reset = entity.clone();

        render_ai_drawer(
            &self.ai_drawer,
            &provider_label,
            &self.ai_instruction_input,
            &self.ai_category_rename_input,
            self.theme,
            self.locale,
            AiDrawerCallbacks {
                on_start_scan: Box::new(move |window, cx| {
                    e_scan.update(cx, |this, cx| this.start_ai_scan(window, cx));
                }),
                on_cancel: Box::new(move |_, cx| {
                    e_cancel.update(cx, |this, cx| {
                        this.ai_drawer.reset_to_idle();
                        cx.notify();
                    });
                }),
                on_add_current_folder: Box::new(move |_, cx| {
                    e_add_src.update(cx, |this, cx| {
                        if let Some(dir) = this.current_fs_dir() {
                            if !this.ai_drawer.source_roots.contains(&dir) {
                                this.ai_drawer.source_roots.push(dir.clone());
                            }
                            if !this.ai_drawer.allowed_target_roots.contains(&dir) {
                                this.ai_drawer.allowed_target_roots.push(dir);
                            }
                            cx.notify();
                        }
                    });
                }),
                on_remove_source_root: Box::new(move |idx, _, cx| {
                    e_rem_src.update(cx, |this, cx| {
                        if this.ai_drawer.source_roots.len() > 1
                            && idx < this.ai_drawer.source_roots.len()
                        {
                            this.ai_drawer.source_roots.remove(idx);
                            cx.notify();
                        }
                    });
                }),
                on_add_current_target_root: Box::new(move |_, cx| {
                    e_add_tgt.update(cx, |this, cx| {
                        if let Some(dir) = this.current_fs_dir()
                            && !this.ai_drawer.allowed_target_roots.contains(&dir)
                        {
                            this.ai_drawer.allowed_target_roots.push(dir);
                            cx.notify();
                        }
                    });
                }),
                on_remove_target_root: Box::new(move |idx, _, cx| {
                    e_rem_tgt.update(cx, |this, cx| {
                        if this.ai_drawer.allowed_target_roots.len() > 1
                            && idx < this.ai_drawer.allowed_target_roots.len()
                        {
                            this.ai_drawer.allowed_target_roots.remove(idx);
                            cx.notify();
                        }
                    });
                }),
                on_reset_target_roots: Box::new(move |_, cx| {
                    e_reset_tgt.update(cx, |this, cx| {
                        this.ai_drawer
                            .allowed_target_roots
                            .clone_from(&this.ai_drawer.source_roots);
                        cx.notify();
                    });
                }),
                on_set_scan_depth: Box::new(move |depth: ScanDepth, _, cx| {
                    e_depth.update(cx, |this, cx| {
                        this.ai_drawer.scan_depth = depth;
                        cx.notify();
                    });
                }),
                on_set_preset: Box::new(move |preset: OrganizationPreset, _, cx| {
                    e_preset.update(cx, |this, cx| {
                        this.ai_drawer.preset = preset;
                        cx.notify();
                    });
                }),
                on_toggle_rename_ambiguous: Box::new(move |_, cx| {
                    e_rename.update(cx, |this, cx| {
                        this.ai_drawer.allow_rename_ambiguous =
                            !this.ai_drawer.allow_rename_ambiguous;
                        cx.notify();
                    });
                }),
                on_toggle_deep_summary: Box::new(move |_, cx| {
                    e_deep.update(cx, |this, cx| {
                        this.ai_drawer.deep_summary = !this.ai_drawer.deep_summary;
                        cx.notify();
                    });
                }),
                on_set_language_mode: Box::new(move |mode: AiLanguageMode, _, cx| {
                    e_lang.update(cx, |this, cx| {
                        this.ai_drawer.language_mode = mode;
                        cx.notify();
                    });
                }),
                on_toggle_exclude_cloud: Box::new(move |_, cx| {
                    e_cloud.update(cx, |this, cx| {
                        this.ai_drawer.exclude_cloud_placeholders =
                            !this.ai_drawer.exclude_cloud_placeholders;
                        cx.notify();
                    });
                }),
                on_toggle_include_snippets: Box::new(move |_, cx| {
                    e_snippets.update(cx, |this, cx| {
                        this.ai_drawer.toggle_include_snippets();
                        cx.notify();
                    });
                }),
                on_open_payload_preview: Box::new(move |_, cx| {
                    e_open_preview.update(cx, |this, cx| {
                        this.ai_drawer.payload_preview_open = true;
                        cx.notify();
                    });
                }),
                on_proceed_to_plan: Box::new(move |window, cx| {
                    e_proceed.update(cx, |this, cx| {
                        if let AiDrawerStage::CloudPrivacyGate {
                            snapshot,
                            include_snippets,
                            ..
                        } = &this.ai_drawer.stage
                        {
                            let snap = snapshot.clone();
                            let inc = *include_snippets;
                            let active_cfg = this.active_provider_config();
                            this.start_ai_planning(snap, inc, active_cfg, window, cx);
                        }
                    });
                }),
                on_toggle_category: Box::new(move |indices, _, cx| {
                    e_toggle_cat.update(cx, |this, cx| {
                        this.ai_drawer.toggle_category_ops(&indices);
                        cx.notify();
                    });
                }),
                on_toggle_op: Box::new(move |idx, _, cx| {
                    e_toggle_op.update(cx, |this, cx| {
                        this.ai_drawer.toggle_op(idx);
                        cx.notify();
                    });
                }),
                on_begin_edit_category: Box::new(move |dir, window, cx| {
                    e_begin_edit.update(cx, |this, cx| {
                        let current_name = this
                            .ai_drawer
                            .approval
                            .renamed_target_dirs
                            .get(&dir)
                            .unwrap_or(&dir)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        this.ai_drawer.editing_category = Some(dir);
                        this.ai_category_rename_input.update(cx, |input, cx| {
                            input.set_value(current_name, window, cx);
                        });
                        cx.notify();
                    });
                }),
                on_commit_edit_category: Box::new(move |dir, _, cx| {
                    e_commit_edit.update(cx, |this, cx| {
                        let new_name = this.ai_category_rename_input.read(cx).value().to_string();
                        this.ai_drawer.rename_target_dir(dir, &new_name);
                        this.ai_drawer.editing_category = None;
                        cx.notify();
                    });
                }),
                on_cancel_edit_category: Box::new(move |_, cx| {
                    e_cancel_edit.update(cx, |this, cx| {
                        this.ai_drawer.editing_category = None;
                        cx.notify();
                    });
                }),
                on_apply_plan: Box::new(move |window, cx| {
                    e_apply.update(cx, |this, cx| this.apply_ai_plan(window, cx));
                }),
                on_undo_tx: Box::new(move |tx_id, window, cx| {
                    e_undo.update(cx, |this, cx| this.undo_ai_transaction(tx_id, window, cx));
                }),
                on_reset_idle: Box::new(move |_, cx| {
                    e_reset.update(cx, |this, cx| {
                        this.ai_drawer.reset_to_idle();
                        if let Ok(txs) = this.journal_store.list_recent() {
                            this.ai_drawer.recent_transactions = txs;
                        }
                        cx.notify();
                    });
                }),
            },
        )
    }

    pub(super) fn render_ai_payload_modal(
        &self,
        entity: &Entity<Self>,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let custom = self.ai_instruction_input.read(cx).value().to_string();
        let opts = self
            .ai_drawer
            .build_planner_options(self.locale, Some(custom));
        let is_local = self.active_provider_config().is_local;
        let e_close = entity.clone();
        render_payload_preview_modal(
            &self.ai_drawer,
            &opts,
            is_local,
            self.theme,
            self.locale,
            Box::new(move |_, cx| {
                e_close.update(cx, |this, cx| {
                    this.ai_drawer.payload_preview_open = false;
                    cx.notify();
                });
            }),
        )
    }

    fn start_ai_scan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_drawer.source_roots.is_empty() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_check = Arc::clone(&cancel);
        self.ai_drawer.cancel_flag = Arc::clone(&cancel);
        self.ai_drawer.op_gen = self.ai_drawer.op_gen.wrapping_add(1);
        let op_gen = self.ai_drawer.op_gen;
        self.ai_drawer.stage = AiDrawerStage::Scanning;
        self.ai_drawer.last_undo_report = None;
        cx.notify();

        let cfg = self.ai_drawer.build_scan_config();
        let interner = Arc::clone(&self.interner);

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { scan_for_organization(&cfg, &interner, &cancel) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if cancel_check.load(Ordering::Acquire) || view.ai_drawer.op_gen != op_gen {
                    return;
                }
                match res {
                    Ok(snapshot) => {
                        let active_cfg = view.active_provider_config();
                        let is_local = active_cfg.is_local;
                        let auto_proceed = view.ai_drawer.auto_proceed_local;
                        view.ai_drawer
                            .on_scan_complete(snapshot, is_local, auto_proceed);
                        if matches!(view.ai_drawer.stage, AiDrawerStage::Planning)
                            && let Some(snap) = view.ai_drawer.pending_local_snapshot.take()
                        {
                            let inc = snap.peeked_count > 0 || view.ai_drawer.deep_summary;
                            view.start_ai_planning(snap, inc, active_cfg, window, cx);
                            return;
                        }
                    }
                    Err(err) => {
                        view.ai_drawer.stage = AiDrawerStage::Error(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_ai_planning(
        &mut self,
        snapshot: ScanSnapshot,
        include_snippets: bool,
        provider_cfg: ProviderConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_check = Arc::clone(&cancel);
        self.ai_drawer.cancel_flag = Arc::clone(&cancel);
        self.ai_drawer.op_gen = self.ai_drawer.op_gen.wrapping_add(1);
        let op_gen = self.ai_drawer.op_gen;
        self.ai_drawer.payload_preview_open = false;
        self.ai_drawer.stage = AiDrawerStage::Planning;
        cx.notify();

        let api_key = read_provider_api_key(&provider_cfg.id);
        let custom = self.ai_instruction_input.read(cx).value().to_string();
        let opts = self
            .ai_drawer
            .build_planner_options(self.locale, Some(custom));
        let policy = self.ai_drawer.build_safety_policy();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let provider = build_provider(&provider_cfg, api_key)?;
                    plan_and_validate(
                        provider.as_ref(),
                        &snapshot,
                        &opts,
                        &policy,
                        include_snippets,
                        &cancel,
                    )
                })
                .await;
            let _ = this.update_in(cx, |view, _, cx| {
                if cancel_check.load(Ordering::Acquire) || view.ai_drawer.op_gen != op_gen {
                    return;
                }
                match res {
                    Ok(validated) => view.ai_drawer.set_validated_plan(validated),
                    Err(err) => view.ai_drawer.stage = AiDrawerStage::Error(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_ai_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let old_stage = std::mem::replace(&mut self.ai_drawer.stage, AiDrawerStage::Executing);
        let AiDrawerStage::Reviewing(plan) = old_stage else {
            self.ai_drawer.stage = old_stage;
            return;
        };
        let approved = match plan.approve(&self.ai_drawer.approval) {
            Ok(p) => p,
            Err(err) => {
                self.ai_drawer.stage = AiDrawerStage::Error(err.to_string());
                cx.notify();
                return;
            }
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_check = Arc::clone(&cancel);
        self.ai_drawer.cancel_flag = Arc::clone(&cancel);
        self.ai_drawer.op_gen = self.ai_drawer.op_gen.wrapping_add(1);
        let op_gen = self.ai_drawer.op_gen;
        self.ai_drawer.exec_progress = None;
        let store = Arc::clone(&self.journal_store);
        let affected_dirs = self.ai_drawer.affected_directories();
        let (prog_tx, prog_rx) = unbounded();
        cx.notify();

        let bg = cx
            .background_executor()
            .spawn(async move { approved.execute(&store, &cancel, Some(&prog_tx)) });

        cx.spawn_in(window, async move |this, cx| {
            while !bg.is_ready() {
                while let Ok(p) = prog_rx.try_recv() {
                    let cc = Arc::clone(&cancel_check);
                    let _ = this.update_in(cx, |view, _, cx| {
                        if cc.load(Ordering::Acquire) || view.ai_drawer.op_gen != op_gen {
                            return;
                        }
                        view.ai_drawer.exec_progress = Some(p);
                        cx.notify();
                    });
                }
                cx.background_executor()
                    .timer(Duration::from_millis(32))
                    .await;
            }
            let res = bg.await;
            let _ = this.update_in(cx, |view, window, cx| {
                if cancel_check.load(Ordering::Acquire) || view.ai_drawer.op_gen != op_gen {
                    return;
                }
                view.ai_drawer.exec_progress = None;
                match res {
                    Ok(report) => {
                        view.ai_drawer.stage = AiDrawerStage::Done(report);
                        if let Ok(txs) = view.journal_store.list_recent() {
                            view.ai_drawer.recent_transactions = txs;
                        }
                        view.refresh_affected_tabs(&affected_dirs, window, cx);
                    }
                    Err(err) => {
                        view.ai_drawer.stage = AiDrawerStage::Error(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn undo_ai_transaction(&mut self, tx_id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_drawer.undo_in_flight {
            return;
        }
        self.ai_drawer.undo_in_flight = true;
        cx.notify();

        let store = Arc::clone(&self.journal_store);
        let affected_dirs = self.ai_drawer.affected_directories();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { store.undo_transaction(tx_id) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.ai_drawer.undo_in_flight = false;
                match res {
                    Ok(report) => {
                        if report.failed_restores.is_empty() {
                            view.incomplete_txs.retain(|tx| tx.tx_id != tx_id);
                        }
                        view.ai_drawer.last_undo_report = Some(report);
                        if let Ok(txs) = view.journal_store.list_recent() {
                            view.ai_drawer.recent_transactions = txs;
                        }
                        if matches!(view.ai_drawer.stage, AiDrawerStage::Done(_)) {
                            view.ai_drawer.stage = AiDrawerStage::Idle;
                        }
                        view.refresh_affected_tabs(&affected_dirs, window, cx);
                    }
                    Err(err) => {
                        view.ai_drawer.stage = AiDrawerStage::Error(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_affected_tabs(
        &mut self,
        affected_dirs: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_refresh_self = self.current_fs_dir().is_some_and(|dir| {
            affected_dirs.is_empty()
                || affected_dirs
                    .iter()
                    .any(|d| d == &dir || dir.starts_with(d) || d.starts_with(&dir))
        });
        if should_refresh_self {
            self.refresh_all_panes(window, cx);
        }
    }

    pub(super) fn open_settings_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = self.app_state.borrow().settings().clone();
        self.settings_modal.open(&settings, &self.provider_store);
        self.sync_settings_inputs(window, cx);
        window.focus(&self.settings_focus_handle, cx);
        cx.notify();
    }

    fn sync_settings_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prof) = self.settings_modal.provider_store.active_profile() {
            let base = prof.base_url.clone();
            let model = prof.model.clone();
            self.settings_base_url_input.update(cx, |input, cx| {
                input.set_value(base, window, cx);
            });
            self.settings_model_input.update(cx, |input, cx| {
                input.set_value(model, window, cx);
            });
            self.settings_api_key_input.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
            });
        }
    }

    fn sync_active_profile_from_inputs(&mut self, cx: &Context<Self>) {
        let base_url = self.settings_base_url_input.read(cx).value().to_string();
        let model = self.settings_model_input.read(cx).value().to_string();
        let idx = self.settings_modal.provider_store.active_index;
        if let Some(prof) = self.settings_modal.provider_store.profiles.get_mut(idx) {
            if !base_url.trim().is_empty() {
                base_url.trim().clone_into(&mut prof.base_url);
            }
            if !model.trim().is_empty() {
                model.trim().clone_into(&mut prof.model);
            }
        }
    }

    fn save_settings_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_active_profile_from_inputs(cx);
        let pending_key = self.settings_api_key_input.read(cx).value().to_string();
        if !pending_key.trim().is_empty() {
            if let Err(err) = self.settings_modal.save_active_api_key(&pending_key) {
                self.settings_modal.status_message = Some(err);
                cx.notify();
                return;
            }
            self.settings_api_key_input.update(cx, |input, cx| {
                input.set_value(String::new(), window, cx);
            });
        }
        let new_settings = self.settings_modal.draft_settings.clone().clamped();

        if let Some(path) = default_settings_path()
            && let Err(err) = save_settings_atomic(&path, &new_settings)
        {
            self.settings_modal.status_message = Some(err.to_string());
            cx.notify();
            return;
        }
        if let Some(path) = default_providers_path()
            && let Err(err) =
                save_provider_profiles_atomic(&path, &self.settings_modal.provider_store)
        {
            self.settings_modal.status_message = Some(err);
            cx.notify();
            return;
        }

        let new_sort_col = new_settings.default_sort_column;
        let new_sort_dir = new_settings.default_sort_direction;
        let new_group_by = new_settings.default_group_by;
        let sort_or_group_changed = {
            let state = self.app_state.borrow();
            let old = state.settings();
            old.default_sort_column != new_sort_col
                || old.default_sort_direction != new_sort_dir
                || old.default_group_by != new_group_by
        };

        self.provider_store = self.settings_modal.provider_store.clone();
        self.locale = new_settings.locale.unwrap_or_else(detect_system_locale);
        self.theme = FluentTheme::for_preference(new_settings.theme);
        self.theme.sync_gpui_theme(cx);
        if let Err(err) = apply_mica_alt_to_window(window, self.theme.dwm_dark) {
            tracing::debug!(?err, "failed to update Mica Alt dark mode");
        }
        self.ai_drawer.seed_from_settings(&new_settings);
        let shortcuts_snapshot = new_settings.shortcuts.clone();
        {
            let mut state = self.app_state.borrow_mut();
            *state.settings_mut() = new_settings;
        }
        if sort_or_group_changed {
            self.apply_sort_and_group_to_all_panes(new_sort_col, new_sort_dir, new_group_by, cx);
        }
        reload_all_keybindings(cx, &shortcuts_snapshot);
        self.settings_modal.recording_shortcut = None;
        self.settings_modal.is_open = false;
        let focus = self.pane_file_list(self.active_pane).focus_handle.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Wires GPUI callbacks for all 3 Settings modal tabs (General, Shortcuts, AI Providers)"
    )]
    pub(super) fn render_settings_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        let e_close = entity.clone();
        let e_save = entity.clone();
        let e_tab = entity.clone();
        let e_locale = entity.clone();
        let e_theme = entity.clone();
        let e_def_sort = entity.clone();
        let e_def_grp = entity.clone();
        let e_prev_sz = entity.clone();
        let e_prev_meta = entity.clone();
        let e_show_ext = entity.clone();
        let e_addr_add = entity.clone();
        let e_addr_tog = entity.clone();
        let e_addr_rm = entity.clone();
        let e_maxpin_unlim = entity.clone();
        let e_maxpin_adj = entity.clone();
        let e_conf_move = entity.clone();
        let e_conf_rb = entity.clone();
        let e_thumb = entity.clone();
        let e_search = entity.clone();
        let e_journal = entity.clone();
        let e_set_def = entity.clone();
        let e_rest_def = entity.clone();
        let e_tog_item = entity.clone();
        let e_tog_shift = entity.clone();
        let e_draft_shift = entity.clone();
        let e_add_cust = entity.clone();
        let e_tog_cust = entity.clone();
        let e_rm_cust = entity.clone();
        let e_tog_new = entity.clone();
        let e_add_new = entity.clone();
        let e_rm_new = entity.clone();
        let e_rec = entity.clone();
        let e_cap = entity.clone();
        let e_reset_one = entity.clone();
        let e_reset_all = entity.clone();
        let e_sel_prof = entity.clone();
        let e_add_prof = entity.clone();
        let e_kind = entity.clone();
        let e_local = entity.clone();
        let e_save_key = entity.clone();
        let e_clear_key = entity.clone();

        render_settings_modal(
            &self.settings_modal,
            &self.settings_focus_handle,
            &self.settings_base_url_input,
            &self.settings_model_input,
            &self.settings_api_key_input,
            &self.settings_custom_label_input,
            &self.settings_custom_cmd_input,
            &self.settings_custom_args_input,
            &self.settings_new_label_input,
            &self.settings_new_ext_input,
            &self.settings_addr_trigger_input,
            &self.settings_addr_cmd_input,
            &self.settings_addr_args_input,
            self.theme,
            self.locale,
            SettingsModalCallbacks {
                on_close: Box::new(move |window, cx| {
                    e_close.update(cx, |this, cx| {
                        this.settings_modal.recording_shortcut = None;
                        this.settings_modal.is_open = false;
                        let focus = this.pane_file_list(this.active_pane).focus_handle.clone();
                        window.focus(&focus, cx);
                        cx.notify();
                    });
                }),
                on_save: Box::new(move |window, cx| {
                    e_save.update(cx, |this, cx| this.save_settings_modal(window, cx));
                }),
                on_set_tab: Box::new(move |tab, window, cx| {
                    e_tab.update(cx, |this, cx| {
                        this.settings_modal.active_tab = tab;
                        this.settings_modal.recording_shortcut = None;
                        window.focus(&this.settings_focus_handle, cx);
                        cx.notify();
                    });
                }),
                on_set_locale: Box::new(move |loc, _, cx| {
                    e_locale.update(cx, |this, cx| {
                        this.settings_modal.draft_settings.locale = Some(loc);
                        cx.notify();
                    });
                }),
                on_set_theme: Box::new(move |thm: ThemePreference, _, cx| {
                    e_theme.update(cx, |this, cx| {
                        this.settings_modal.draft_settings.theme = thm;
                        cx.notify();
                    });
                }),
                on_set_default_sort: Box::new(move |(col, dir), _, cx| {
                    e_def_sort.update(cx, |this, cx| {
                        this.settings_modal.draft_settings.default_sort_column = col;
                        this.settings_modal.draft_settings.default_sort_direction = dir;
                        cx.notify();
                    });
                }),
                on_set_default_group_by: Box::new(move |grp, _, cx| {
                    e_def_grp.update(cx, |this, cx| {
                        this.settings_modal.draft_settings.default_group_by = grp;
                        cx.notify();
                    });
                }),
                on_set_preview_size: Box::new(move |sz, _, cx| {
                    e_prev_sz.update(cx, |this, cx| {
                        this.settings_modal.draft_settings.preview_size = sz;
                        cx.notify();
                    });
                }),
                on_toggle_show_preview_metadata: Box::new(move |_, cx| {
                    e_prev_meta.update(cx, |this, cx| {
                        let cur = this.settings_modal.draft_settings.show_preview_metadata;
                        this.settings_modal.draft_settings.show_preview_metadata = !cur;
                        cx.notify();
                    });
                }),
                on_toggle_show_extensions: Box::new(move |_, cx| {
                    e_show_ext.update(cx, |this, cx| {
                        let cur = this.settings_modal.draft_settings.show_file_extensions;
                        this.settings_modal.draft_settings.show_file_extensions = !cur;
                        cx.notify();
                    });
                }),
                on_add_address_command: Box::new(move |window, cx| {
                    e_addr_add.update(cx, |this, cx| {
                        let trigger = this
                            .settings_addr_trigger_input
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        let command = this
                            .settings_addr_cmd_input
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        let args = this
                            .settings_addr_args_input
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        if !trigger.is_empty() && !command.is_empty() {
                            this.settings_modal
                                .draft_settings
                                .address_bar_commands
                                .push(explorer_core::AddressBarCommand {
                                    trigger,
                                    command,
                                    args,
                                    enabled: true,
                                });
                            this.settings_addr_trigger_input.update(cx, |i, cx| {
                                i.set_value("", window, cx);
                            });
                            this.settings_addr_cmd_input.update(cx, |i, cx| {
                                i.set_value("", window, cx);
                            });
                            this.settings_addr_args_input.update(cx, |i, cx| {
                                i.set_value("", window, cx);
                            });
                            cx.notify();
                        }
                    });
                }),
                on_toggle_address_command: Box::new(move |idx, _, cx| {
                    e_addr_tog.update(cx, |this, cx| {
                        if let Some(cmd) = this
                            .settings_modal
                            .draft_settings
                            .address_bar_commands
                            .get_mut(idx)
                        {
                            cmd.enabled = !cmd.enabled;
                            cx.notify();
                        }
                    });
                }),
                on_remove_address_command: Box::new(move |idx, _, cx| {
                    e_addr_rm.update(cx, |this, cx| {
                        let list = &mut this.settings_modal.draft_settings.address_bar_commands;
                        if idx < list.len() {
                            list.remove(idx);
                            cx.notify();
                        }
                    });
                }),
                on_set_max_pinned_unlimited: Box::new(move |_, cx| {
                    e_maxpin_unlim.update(cx, |this, cx| {
                        this.settings_modal.draft_settings.max_pinned_folders = None;
                        cx.notify();
                    });
                }),
                on_adjust_max_pinned: Box::new(move |delta, _, cx| {
                    e_maxpin_adj.update(cx, |this, cx| {
                        let cur = this
                            .settings_modal
                            .draft_settings
                            .max_pinned_folders
                            .unwrap_or(10);
                        let next = if delta.is_negative() {
                            cur.saturating_sub(delta.unsigned_abs()).max(1)
                        } else {
                            cur.saturating_add(delta.cast_unsigned())
                        };
                        this.settings_modal.draft_settings.max_pinned_folders = Some(next);
                        cx.notify();
                    });
                }),
                on_toggle_confirm_move_recycle: Box::new(move |_, cx| {
                    e_conf_move.update(cx, |this, cx| {
                        let cur = this
                            .settings_modal
                            .draft_settings
                            .confirm_move_to_recycle_bin;
                        this.settings_modal
                            .draft_settings
                            .confirm_move_to_recycle_bin = !cur;
                        cx.notify();
                    });
                }),
                on_toggle_confirm_recycle_delete: Box::new(move |_, cx| {
                    e_conf_rb.update(cx, |this, cx| {
                        let cur = this
                            .settings_modal
                            .draft_settings
                            .confirm_recycle_bin_delete;
                        this.settings_modal
                            .draft_settings
                            .confirm_recycle_bin_delete = !cur;
                        cx.notify();
                    });
                }),
                on_adjust_thumb_mb: Box::new(move |delta, _, cx| {
                    e_thumb.update(cx, |this, cx| {
                        let cur = i32::from(this.settings_modal.draft_settings.thumbnail_cache_mb);
                        let next = (cur + i32::from(delta)).clamp(4, 32);
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        {
                            this.settings_modal.draft_settings.thumbnail_cache_mb = next as u16;
                        }
                        cx.notify();
                    });
                }),
                on_adjust_search_mb: Box::new(move |delta, _, cx| {
                    e_search.update(cx, |this, cx| {
                        let cur = i32::from(this.settings_modal.draft_settings.search_index_mb);
                        let next = (cur + i32::from(delta)).clamp(2, 15);
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        {
                            this.settings_modal.draft_settings.search_index_mb = next as u16;
                        }
                        cx.notify();
                    });
                }),
                on_adjust_journal_retention: Box::new(move |delta, _, cx| {
                    e_journal.update(cx, |this, cx| {
                        let cur = this.settings_modal.draft_settings.journal_retention;
                        let next = if delta.is_negative() {
                            cur.saturating_sub(delta.unsigned_abs()).max(1)
                        } else {
                            cur.saturating_add(delta.cast_unsigned()).min(100)
                        };
                        this.settings_modal.draft_settings.journal_retention = next;
                        cx.notify();
                    });
                }),
                on_set_default_explorer: Box::new(move |_, cx| {
                    e_set_def.update(cx, |this, cx| {
                        match set_as_default_file_explorer() {
                            Ok(()) => {
                                this.settings_modal.is_default_explorer =
                                    is_default_file_explorer();
                                this.settings_modal.status_message = None;
                            }
                            Err(err) => {
                                this.settings_modal.status_message = Some(err.to_string());
                            }
                        }
                        cx.notify();
                    });
                }),
                on_restore_windows_explorer: Box::new(move |_, cx| {
                    e_rest_def.update(cx, |this, cx| {
                        match restore_windows_default_explorer() {
                            Ok(()) => {
                                this.settings_modal.is_default_explorer =
                                    is_default_file_explorer();
                                this.settings_modal.status_message = None;
                            }
                            Err(err) => {
                                this.settings_modal.status_message = Some(err.to_string());
                            }
                        }
                        cx.notify();
                    });
                }),
                on_open_windows_default_apps: Box::new(move |_, _| {
                    if let Err(err) = open_windows_default_apps_settings() {
                        tracing::warn!(?err, "failed to open Windows Default Apps settings");
                    }
                }),
                on_toggle_menu_item: Box::new(move |(id, def_shift), _, cx| {
                    e_tog_item.update(cx, |this, cx| {
                        this.settings_modal
                            .draft_settings
                            .context_menu
                            .toggle_item_enabled(&id, def_shift);
                        cx.notify();
                    });
                }),
                on_toggle_menu_item_shift: Box::new(move |(id, def_shift), _, cx| {
                    e_tog_shift.update(cx, |this, cx| {
                        this.settings_modal
                            .draft_settings
                            .context_menu
                            .toggle_item_shift_only(&id, def_shift);
                        cx.notify();
                    });
                }),
                on_toggle_draft_custom_shift: Box::new(move |_, cx| {
                    e_draft_shift.update(cx, |this, cx| {
                        this.settings_modal.draft_custom_shift_only =
                            !this.settings_modal.draft_custom_shift_only;
                        cx.notify();
                    });
                }),
                on_add_custom_menu_item: Box::new(move |window, cx| {
                    e_add_cust.update(cx, |this, cx| {
                        let label = this
                            .settings_custom_label_input
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        let command = this
                            .settings_custom_cmd_input
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        let args = this
                            .settings_custom_args_input
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        if !label.is_empty() && !command.is_empty() {
                            let id = format!("custom:{}", uuid::Uuid::new_v4());
                            this.settings_modal
                                .draft_settings
                                .context_menu
                                .custom_entries
                                .push(explorer_core::CustomMenuEntry {
                                    id,
                                    label,
                                    command,
                                    args,
                                    shift_only: this.settings_modal.draft_custom_shift_only,
                                    enabled: true,
                                });
                            this.settings_custom_label_input.update(cx, |i, cx| {
                                i.set_value("", window, cx);
                            });
                            this.settings_custom_cmd_input.update(cx, |i, cx| {
                                i.set_value("", window, cx);
                            });
                            this.settings_custom_args_input.update(cx, |i, cx| {
                                i.set_value("", window, cx);
                            });
                            cx.notify();
                        }
                    });
                }),
                on_toggle_custom_menu_item: Box::new(move |idx, _, cx| {
                    e_tog_cust.update(cx, |this, cx| {
                        if let Some(item) = this
                            .settings_modal
                            .draft_settings
                            .context_menu
                            .custom_entries
                            .get_mut(idx)
                        {
                            item.enabled = !item.enabled;
                            cx.notify();
                        }
                    });
                }),
                on_remove_custom_menu_item: Box::new(move |idx, _, cx| {
                    e_rm_cust.update(cx, |this, cx| {
                        let list = &mut this
                            .settings_modal
                            .draft_settings
                            .context_menu
                            .custom_entries;
                        if idx < list.len() {
                            list.remove(idx);
                            cx.notify();
                        }
                    });
                }),
                on_toggle_new_template: Box::new(move |tpl_id, _, cx| {
                    e_tog_new.update(cx, |this, cx| {
                        this.settings_modal
                            .draft_settings
                            .context_menu
                            .toggle_new_template(&tpl_id);
                        cx.notify();
                    });
                }),
                on_add_custom_new_item: Box::new(move |window, cx| {
                    e_add_new.update(cx, |this, cx| {
                        let label = this
                            .settings_new_label_input
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        let raw_ext = this
                            .settings_new_ext_input
                            .read(cx)
                            .value()
                            .trim()
                            .to_owned();
                        if !label.is_empty() && !raw_ext.is_empty() {
                            let extension = if raw_ext.starts_with('.') {
                                raw_ext
                            } else {
                                format!(".{raw_ext}")
                            };
                            this.settings_modal
                                .draft_settings
                                .context_menu
                                .custom_new_entries
                                .push(explorer_core::CustomNewEntry {
                                    extension,
                                    label,
                                    template_text: String::new(),
                                    enabled: true,
                                });
                            this.settings_new_label_input.update(cx, |i, cx| {
                                i.set_value("", window, cx);
                            });
                            this.settings_new_ext_input.update(cx, |i, cx| {
                                i.set_value("", window, cx);
                            });
                            cx.notify();
                        }
                    });
                }),
                on_remove_custom_new_item: Box::new(move |idx, _, cx| {
                    e_rm_new.update(cx, |this, cx| {
                        let list = &mut this
                            .settings_modal
                            .draft_settings
                            .context_menu
                            .custom_new_entries;
                        if idx < list.len() {
                            list.remove(idx);
                            cx.notify();
                        }
                    });
                }),
                on_begin_record_shortcut: Box::new(move |action, window, cx| {
                    e_rec.update(cx, |this, cx| {
                        this.settings_modal.recording_shortcut = Some(action);
                        window.focus(&this.settings_focus_handle, cx);
                        cx.notify();
                    });
                }),
                on_capture_shortcut_key: Box::new(move |event, _, cx| {
                    e_cap.update(cx, |this, cx| {
                        let Some(action) = this.settings_modal.recording_shortcut else {
                            return;
                        };
                        if event.keystroke.key.eq_ignore_ascii_case("escape") {
                            this.settings_modal.recording_shortcut = None;
                            cx.notify();
                            return;
                        }
                        if let Some(binding) = key_event_to_shortcut(event) {
                            this.settings_modal
                                .draft_settings
                                .shortcuts
                                .insert(action.config_key().to_owned(), binding);
                            this.settings_modal.recording_shortcut = None;
                            cx.notify();
                        }
                    });
                }),
                on_reset_shortcut: Box::new(move |action, _, cx| {
                    e_reset_one.update(cx, |this, cx| {
                        this.settings_modal
                            .draft_settings
                            .shortcuts
                            .remove(action.config_key());
                        if this.settings_modal.recording_shortcut == Some(action) {
                            this.settings_modal.recording_shortcut = None;
                        }
                        cx.notify();
                    });
                }),
                on_reset_all_shortcuts: Box::new(move |_, cx| {
                    e_reset_all.update(cx, |this, cx| {
                        this.settings_modal.draft_settings.shortcuts.clear();
                        this.settings_modal.recording_shortcut = None;
                        cx.notify();
                    });
                }),
                on_select_profile: Box::new(move |idx, window, cx| {
                    e_sel_prof.update(cx, |this, cx| {
                        this.sync_active_profile_from_inputs(cx);
                        if idx < this.settings_modal.provider_store.profiles.len() {
                            this.settings_modal.provider_store.active_index = idx;
                            this.settings_modal.refresh_key_presence();
                            this.sync_settings_inputs(window, cx);
                            cx.notify();
                        }
                    });
                }),
                on_add_profile: Box::new(move |window, cx| {
                    e_add_prof.update(cx, |this, cx| {
                        this.sync_active_profile_from_inputs(cx);
                        this.settings_modal.add_custom_profile();
                        this.sync_settings_inputs(window, cx);
                        cx.notify();
                    });
                }),
                on_set_provider_kind: Box::new(move |kind: ProviderKind, _, cx| {
                    e_kind.update(cx, |this, cx| {
                        let idx = this.settings_modal.provider_store.active_index;
                        if let Some(p) = this.settings_modal.provider_store.profiles.get_mut(idx) {
                            p.kind = kind;
                            if kind != ProviderKind::OpenAiCompat {
                                p.is_local = false;
                            }
                        }
                        cx.notify();
                    });
                }),
                on_toggle_provider_local: Box::new(move |_, cx| {
                    e_local.update(cx, |this, cx| {
                        let idx = this.settings_modal.provider_store.active_index;
                        if let Some(p) = this.settings_modal.provider_store.profiles.get_mut(idx) {
                            if p.kind == ProviderKind::OpenAiCompat {
                                p.is_local = !p.is_local;
                            } else {
                                p.is_local = false;
                            }
                        }
                        cx.notify();
                    });
                }),
                on_save_api_key: Box::new(move |window, cx| {
                    e_save_key.update(cx, |this, cx| {
                        let key_val = this.settings_api_key_input.read(cx).value().to_string();
                        if !key_val.trim().is_empty() {
                            if this.settings_modal.save_active_api_key(&key_val).is_ok() {
                                this.settings_api_key_input.update(cx, |input, cx| {
                                    input.set_value(String::new(), window, cx);
                                });
                            }
                            cx.notify();
                        }
                    });
                }),
                on_clear_api_key: Box::new(move |_, cx| {
                    e_clear_key.update(cx, |this, cx| {
                        this.settings_modal.clear_active_api_key();
                        cx.notify();
                    });
                }),
            },
        )
    }
}
