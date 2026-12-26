//! Comprehensive Workspaces orchestration: capturing full multi-tab + multi-pane (1..=6) +
//! drawer + bookmark layouts, switching seamlessly between saved workspaces, editing metadata,
//! duplicating, deleting, and atomic persistence in `workspaces.toml`.

use std::path::Path;

use explorer_core::{
    SerializedLocation, SortColumn, SortDirection, ViewMode, Workspace, WorkspacePaneState,
    current_unix_epoch_s, default_workspaces_path, save_workspaces_atomic,
};
use explorer_fs::Location;
use gpui_kit::{AnyElement, Context, Entity, Window};
use uuid::Uuid;

use crate::file_list::default_zoom_step_for_view;
use crate::sidebar::normalize_pin_key;
use crate::titlebar::ActiveWorkspaceBadge;
use crate::workspaces_modal::{WorkspacesModalCallbacks, render_workspaces_modal};

use super::ExplorerWindow;

struct CapturedLayout {
    tabs: Vec<WorkspacePaneState>,
    active_tab_index: usize,
    extra_panes: Vec<WorkspacePaneState>,
    preview_open: bool,
    ai_organizer_open: bool,
}

impl ExplorerWindow {
    pub(super) fn active_workspace_badge(&self) -> Option<ActiveWorkspaceBadge> {
        let ws = self.workspaces_store.active_workspace()?;
        Some(ActiveWorkspaceBadge {
            name: ws.name.clone(),
            color: ws.color,
            icon: ws.icon,
        })
    }

    pub(super) fn open_workspaces_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_idx = self.workspaces_store.workspaces.len();
        self.workspaces_modal.open_create(next_idx);
        self.workspace_name_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });
        self.workspace_desc_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        cx.notify();
    }

    fn capture_current_window_layout(&self) -> CapturedLayout {
        let (tabs, active_tab_index, preview_open, ai_organizer_open) = {
            let state = self.app_state.borrow();
            let Some(win) = state.window(self.window_id) else {
                return CapturedLayout {
                    tabs: vec![WorkspacePaneState::default()],
                    active_tab_index: 0,
                    extra_panes: Vec::new(),
                    preview_open: false,
                    ai_organizer_open: false,
                };
            };
            let active_idx = win.active_tab_index();
            let tabs = win
                .tabs()
                .iter()
                .enumerate()
                .map(|(i, tab)| WorkspacePaneState {
                    location: SerializedLocation::from(tab.location()),
                    view_mode: tab.view_mode,
                    sort_column: tab.sort_column,
                    sort_direction: tab.sort_direction,
                    zoom_step: if i == active_idx {
                        self.file_list.zoom_step
                    } else {
                        default_zoom_step_for_view(tab.view_mode)
                    },
                })
                .collect();
            (
                tabs,
                active_idx,
                win.is_preview_open(),
                win.is_ai_organizer_open(),
            )
        };

        let extra_panes = self
            .extra_panes
            .iter()
            .map(|p| WorkspacePaneState {
                location: SerializedLocation::from(p.tab.location()),
                view_mode: p.tab.view_mode,
                sort_column: p.tab.sort_column,
                sort_direction: p.tab.sort_direction,
                zoom_step: p.file_list.zoom_step,
            })
            .collect();

        CapturedLayout {
            tabs,
            active_tab_index,
            extra_panes,
            preview_open,
            ai_organizer_open,
        }
    }

    pub(super) fn submit_workspace_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.workspace_name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let desc = self.workspace_desc_input.read(cx).value().trim().to_owned();
        let color = self.workspaces_modal.draft_color;
        let icon = self.workspaces_modal.draft_icon;

        if let Some(edit_id) = self.workspaces_modal.editing_id.take() {
            if let Some(ws) = self.workspaces_store.find_mut(&edit_id) {
                ws.name = name;
                ws.description = desc;
                ws.color = color;
                ws.icon = icon;
                ws.updated_at_epoch_s = current_unix_epoch_s();
            }
        } else {
            let layout = self.capture_current_window_layout();
            let mut initial_bookmarks = Vec::new();
            if let Some(dir) = self.current_fs_dir() {
                initial_bookmarks.push(dir);
            }
            let id = Uuid::new_v4().to_string();
            let ws = Workspace {
                id: id.clone(),
                name,
                description: desc,
                color,
                icon,
                tabs: layout.tabs,
                active_tab_index: layout.active_tab_index,
                extra_panes: layout.extra_panes,
                pinned_folders: initial_bookmarks,
                preview_open: layout.preview_open,
                ai_organizer_open: layout.ai_organizer_open,
                updated_at_epoch_s: current_unix_epoch_s(),
            };
            self.workspaces_store.upsert(ws);
            self.workspaces_store.active_workspace_id = Some(id);
        }

        self.workspace_name_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.workspace_desc_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.persist_workspaces();
        cx.notify();
    }

    pub(super) fn save_current_to_active_workspace(&mut self, cx: &mut Context<Self>) {
        let Some(active_id) = self.workspaces_store.active_workspace_id.clone() else {
            return;
        };
        let layout = self.capture_current_window_layout();
        if let Some(ws) = self.workspaces_store.find_mut(&active_id) {
            ws.tabs = layout.tabs;
            ws.active_tab_index = layout.active_tab_index;
            ws.extra_panes = layout.extra_panes;
            ws.preview_open = layout.preview_open;
            ws.ai_organizer_open = layout.ai_organizer_open;
            ws.updated_at_epoch_s = current_unix_epoch_s();
            self.persist_workspaces();
            cx.notify();
        }
    }

    pub(super) fn switch_workspace(
        &mut self,
        target_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Auto-save outgoing workspace layout before switching so nothing is ever lost.
        if let Some(prev_id) = self.workspaces_store.active_workspace_id.clone()
            && prev_id != target_id
        {
            let outgoing = self.capture_current_window_layout();
            if let Some(prev_ws) = self.workspaces_store.find_mut(&prev_id) {
                prev_ws.tabs = outgoing.tabs;
                prev_ws.active_tab_index = outgoing.active_tab_index;
                prev_ws.extra_panes = outgoing.extra_panes;
                prev_ws.preview_open = outgoing.preview_open;
                prev_ws.ai_organizer_open = outgoing.ai_organizer_open;
                prev_ws.updated_at_epoch_s = current_unix_epoch_s();
            }
        }

        let Some(target) = self.workspaces_store.find(target_id).cloned() else {
            return;
        };
        self.workspaces_store.active_workspace_id = Some(target.id.clone());

        let tab_specs: Vec<(Location, ViewMode, SortColumn, SortDirection)> = target
            .tabs
            .iter()
            .map(|t| {
                (
                    self.sanitize_navigation_location(t.location.to_location()),
                    t.view_mode,
                    t.sort_column,
                    t.sort_direction,
                )
            })
            .collect();
        let active_zoom = target
            .tabs
            .get(target.active_tab_index)
            .map_or(1, |t| t.zoom_step);

        {
            let mut state = self.app_state.borrow_mut();
            let _ = state.replace_window_tabs(self.window_id, &tab_specs, target.active_tab_index);
            if let Some(win) = state.window_mut(self.window_id) {
                win.set_preview_open(target.preview_open);
                win.set_ai_organizer_open(target.ai_organizer_open);
            }
        }

        let stale_watchers: Vec<_> = self
            .extra_panes
            .drain(..)
            .filter_map(|mut p| p.watcher.take())
            .collect();
        if !stale_watchers.is_empty() {
            cx.background_executor()
                .spawn(async move { drop(stale_watchers) })
                .detach();
        }
        self.active_pane = 0;
        self.file_list.zoom_step = active_zoom;
        self.loaded_location = None;
        self.address_editing = false;
        self.workspaces_modal.is_open = false;

        self.start_pane_directory_load(0, false, window, cx);
        for pane_spec in target.extra_panes.iter().take(5) {
            let loc = self.sanitize_navigation_location(pane_spec.location.to_location());
            self.add_split_pane_with_opts(
                loc,
                pane_spec.view_mode,
                pane_spec.sort_column,
                pane_spec.sort_direction,
                pane_spec.zoom_step,
                false,
                window,
                cx,
            );
        }

        if target.ai_organizer_open {
            self.prepare_ai_drawer_roots(None);
        }
        self.sync_preview(cx);
        self.sync_selection_size(window, cx);
        self.persist_workspaces();
        cx.notify();
    }

    pub(super) fn pin_current_folder_to_active_workspace(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.current_fs_dir() else {
            return;
        };
        let key = normalize_pin_key(&dir);
        if let Some(ws) = self.workspaces_store.active_workspace_mut()
            && !ws
                .pinned_folders
                .iter()
                .any(|p| normalize_pin_key(p) == key)
        {
            ws.pinned_folders.push(dir);
            ws.updated_at_epoch_s = current_unix_epoch_s();
            self.persist_workspaces();
            cx.notify();
        }
    }

    pub(super) fn unpin_workspace_bookmark(&mut self, path: &Path, cx: &mut Context<Self>) {
        let key = normalize_pin_key(path);
        if let Some(ws) = self.workspaces_store.active_workspace_mut() {
            let before = ws.pinned_folders.len();
            ws.pinned_folders.retain(|p| normalize_pin_key(p) != key);
            if ws.pinned_folders.len() != before {
                ws.updated_at_epoch_s = current_unix_epoch_s();
                self.persist_workspaces();
                cx.notify();
            }
        }
    }

    fn persist_workspaces(&mut self) {
        if let Some(path) = default_workspaces_path()
            && let Err(err) = save_workspaces_atomic(&path, &self.workspaces_store)
        {
            tracing::warn!(?err, "failed to persist workspaces.toml");
            self.workspaces_modal.status_message = Some(err.to_string());
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Wires GPUI callbacks for Workspaces Switcher & Manager modal"
    )]
    pub(super) fn render_workspaces_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        let e_close = entity.clone();
        let e_submit = entity.clone();
        let e_cancel_edit = entity.clone();
        let e_color = entity.clone();
        let e_icon = entity.clone();
        let e_switch = entity.clone();
        let e_save_cur = entity.clone();
        let e_edit = entity.clone();
        let e_dup = entity.clone();
        let e_del = entity.clone();
        let e_pin_cur = entity.clone();

        let can_pin_current_folder =
            self.workspaces_store.active_workspace().is_some() && self.current_fs_dir().is_some();

        render_workspaces_modal(
            &self.workspaces_modal,
            &self.workspaces_store,
            &self.workspace_name_input,
            &self.workspace_desc_input,
            can_pin_current_folder,
            self.theme,
            self.locale,
            WorkspacesModalCallbacks {
                on_close: Box::new(move |window, cx| {
                    e_close.update(cx, |this, cx| {
                        this.workspaces_modal.is_open = false;
                        let focus = this.pane_file_list(this.active_pane).focus_handle.clone();
                        window.focus(&focus, cx);
                        cx.notify();
                    });
                }),
                on_submit_form: Box::new(move |window, cx| {
                    e_submit.update(cx, |this, cx| this.submit_workspace_form(window, cx));
                }),
                on_cancel_edit: Box::new(move |window, cx| {
                    e_cancel_edit.update(cx, |this, cx| {
                        this.workspaces_modal.editing_id = None;
                        this.workspace_name_input.update(cx, |input, cx| {
                            input.set_value(String::new(), window, cx);
                        });
                        this.workspace_desc_input.update(cx, |input, cx| {
                            input.set_value(String::new(), window, cx);
                        });
                        cx.notify();
                    });
                }),
                on_set_color: Box::new(move |color, _, cx| {
                    e_color.update(cx, |this, cx| {
                        this.workspaces_modal.draft_color = color;
                        cx.notify();
                    });
                }),
                on_set_icon: Box::new(move |icon, _, cx| {
                    e_icon.update(cx, |this, cx| {
                        this.workspaces_modal.draft_icon = icon;
                        cx.notify();
                    });
                }),
                on_switch: Box::new(move |id, window, cx| {
                    e_switch.update(cx, |this, cx| this.switch_workspace(&id, window, cx));
                }),
                on_save_current: Box::new(move |_, cx| {
                    e_save_cur.update(cx, Self::save_current_to_active_workspace);
                }),
                on_edit: Box::new(move |id, window, cx| {
                    e_edit.update(cx, |this, cx| {
                        if let Some(ws) = this.workspaces_store.find(&id).cloned() {
                            this.workspaces_modal.begin_edit(&ws);
                            this.workspace_name_input.update(cx, |input, cx| {
                                input.set_value(ws.name, window, cx);
                                input.focus(window, cx);
                            });
                            this.workspace_desc_input.update(cx, |input, cx| {
                                input.set_value(ws.description, window, cx);
                            });
                            cx.notify();
                        }
                    });
                }),
                on_duplicate: Box::new(move |id, _, cx| {
                    e_dup.update(cx, |this, cx| {
                        if let Some(src) = this.workspaces_store.find(&id) {
                            let new_name = format!("{} (2)", src.name);
                            let new_id = Uuid::new_v4().to_string();
                            if this.workspaces_store.duplicate(&id, new_id, new_name) {
                                this.persist_workspaces();
                                cx.notify();
                            }
                        }
                    });
                }),
                on_delete: Box::new(move |id, _, cx| {
                    e_del.update(cx, |this, cx| {
                        if this.workspaces_store.remove(&id) {
                            if this.workspaces_modal.editing_id.as_deref() == Some(id.as_str()) {
                                this.workspaces_modal.editing_id = None;
                            }
                            this.persist_workspaces();
                            cx.notify();
                        }
                    });
                }),
                on_pin_current_folder: Box::new(move |_, cx| {
                    e_pin_cur.update(cx, |this, cx| {
                        this.pin_current_folder_to_active_workspace(cx);
                    });
                }),
            },
        )
    }
}
