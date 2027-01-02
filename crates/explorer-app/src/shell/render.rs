//! Root GPUI `Render` implementation for [`ExplorerWindow`], simultaneous Preview + AI Organizer
//! side-by-side drawer rendering, Mouse Back/Forward navigation, 1..=6 split-pane tiling, and
//! Fluent 2 landing views for `This PC`, `Linux (WSL)`, and `Network Locations`.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use explorer_core::{ClipboardOp, TextKey, ViewMode, format_bytes, tr};
use explorer_fs::{
    DriveKind, DropEffect, Location, OleDragDropBridge, stage_archive_entries_for_transfer,
};
use explorer_search::SearchBackend;
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, MouseButton, NavigationDirection,
    ParentElement, Pixels, Render, StatefulInteractiveElement, Styled, Window, div, px, relative,
    rgb,
};

use crate::file_list::{
    ContextMenuProps, DraggedEntries, FileListCallbacks, FileListRenderProps, ZOOM_STEP_DETAILS,
    render_context_menu_overlay, render_file_list, zoom_step_metrics,
};
use crate::icons::{
    AppIcon, location_icon_and_color, palette, quick_access_icon_and_color, render_icon,
    render_tinted_badge,
};
use crate::preview_drawer::render_preview_drawer;
use crate::sidebar::{SidebarCallbacks, quick_access_label, render_sidebar};
use crate::status_bar::render_status_bar;
use crate::titlebar::{TitlebarCallbacks, render_titlebar, tab_title};
use crate::toolbar::{SearchScope, ToolbarCallbacks, ToolbarProps, render_toolbar};

use super::{ExplorerWindow, MAX_SPLIT_PANES, pane_grid_rows};

impl Render for ExplorerWindow {
    #[expect(clippy::too_many_lines, reason = "Root GPUI window layout composition")]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_clipboard = self.sync_system_clipboard_cache();
        if let Ok(mut dst_guard) = self.drop_target_dst.write() {
            *dst_guard = self.current_fs_dir();
        }
        let (tabs, active_tab_index, preview_open, ai_organizer_open) = {
            let state = self.app_state.borrow();
            let Some(win) = state.window(self.window_id) else {
                return div()
                    .size_full()
                    .bg(rgb(self.theme.background))
                    .into_any_element();
            };
            if win.active_tab().is_none() {
                return div()
                    .size_full()
                    .bg(rgb(self.theme.background))
                    .into_any_element();
            }
            (
                win.tabs().to_vec(),
                win.active_tab_index(),
                win.is_preview_open(),
                win.is_ai_organizer_open(),
            )
        };

        let active_pane = self.active_pane.min(self.pane_count().saturating_sub(1));
        let location = self.pane_location(active_pane).unwrap_or(Location::ThisPc);
        let can_back = self.pane_can_go_back(active_pane);
        let can_fwd = self.pane_can_go_forward(active_pane);
        let can_up = location != Location::ThisPc;
        let view_mode = self.pane_view_mode(active_pane);
        let zoom_step = self.pane_zoom_step(active_pane);
        let selection = self.pane_selection(active_pane);

        let selected_count = selection.len();
        let entity = cx.entity();
        let titlebar = self.build_titlebar(&entity, &tabs, active_tab_index, window);
        let toolbar = self.build_toolbar(
            &entity,
            &location,
            can_back,
            can_fwd,
            can_up,
            selected_count > 0,
            has_clipboard,
            view_mode,
            preview_open,
            ai_organizer_open,
        );

        let e_sidebar = entity.clone();
        let e_sidebar_unpin = entity.clone();
        let e_sidebar_drop = entity.clone();
        let e_sidebar_pin_drop = entity.clone();
        let e_sidebar_ws = entity.clone();
        let e_sidebar_ws_unpin = entity.clone();
        let (preview_size, max_pinned_folders, show_file_extensions) = {
            let state = self.app_state.borrow();
            let s = state.settings();
            (s.preview_size, s.max_pinned_folders, s.show_file_extensions)
        };
        let sidebar = render_sidebar(
            &self.sidebar,
            self.workspaces_store.active_workspace(),
            &location,
            max_pinned_folders,
            self.theme,
            self.locale,
            SidebarCallbacks {
                on_navigate: Box::new(move |dest, window, cx| {
                    e_sidebar.update(cx, |this, cx| this.navigate_active_tab(dest, window, cx));
                }),
                on_unpin: Box::new(move |path, _, cx| {
                    e_sidebar_unpin.update(cx, |this, cx| this.toggle_pin_folder(path, cx));
                }),
                on_drop_to_folder: Box::new(move |dst_dir, dragged, is_copy, window, cx| {
                    e_sidebar_drop.update(cx, |this, cx| {
                        this.handle_dropped_entries(dst_dir, dragged, is_copy, window, cx);
                    });
                }),
                on_pin_dropped_folder: Box::new(move |folder, _, cx| {
                    e_sidebar_pin_drop.update(cx, |this, cx| {
                        this.pin_folder_if_unpinned(folder, cx);
                    });
                }),
                on_open_workspaces: Box::new(move |window, cx| {
                    e_sidebar_ws.update(cx, |this, cx| this.open_workspaces_modal(window, cx));
                }),
                on_unpin_workspace_bookmark: Box::new(move |path, _, cx| {
                    e_sidebar_ws_unpin.update(cx, |this, cx| {
                        this.unpin_workspace_bookmark(&path, cx);
                    });
                }),
            },
        );

        let viewport_size = window.viewport_size();
        let drawer_w = px((if preview_open {
            preview_size.width_px()
        } else {
            0.0
        }) + (if ai_organizer_open { 350.0 } else { 0.0 }));
        let canvas_width = (viewport_size.width - px(248.0) - drawer_w).max(px(200.0));

        let body = self.render_body(
            &entity,
            sidebar,
            preview_open,
            preview_size,
            show_file_extensions,
            ai_organizer_open,
            canvas_width,
        );
        let total_items = if self.search_active {
            self.search_results.hits().len()
        } else {
            self.pane_entries(active_pane).len()
        };
        let index_ready = match &location {
            Location::Fs(path) => self
                .services
                .search_coordinator
                .hot_index()
                .supports_scope(path),
            Location::ThisPc
            | Location::Linux
            | Location::NetworkLocations
            | Location::ZipArchive { .. }
            | Location::Shell { .. }
            | Location::Remote { .. } => true,
        };
        let zoom_pct =
            (zoom_step != ZOOM_STEP_DETAILS).then(|| zoom_step_metrics(zoom_step).zoom_pct);
        let e_status_view = entity.clone();
        let e_status_zoom = entity.clone();
        let status_bar = render_status_bar(
            total_items,
            selected_count,
            self.selection_size_summary,
            zoom_pct,
            self.pane_is_loading(active_pane) || self.search_loading || self.busy_op.is_some(),
            view_mode,
            index_ready,
            self.ram_mb,
            self.theme,
            self.locale,
            move |mode, _, cx| {
                e_status_view.update(cx, |this, cx| this.set_view_mode(mode, cx));
            },
            move |_, cx| {
                e_status_zoom.update(cx, |this, cx| this.reset_pane_zoom(this.active_pane, cx));
            },
        );

        let e_mouse_back = entity.clone();
        let e_mouse_fwd = entity.clone();
        let e_ext_drag = entity.clone();

        let mut root = div()
            .size_full()
            .relative()
            .key_context("ExplorerWindow")
            .track_focus(&self.focus_handle)
            .on_drag_move::<DraggedEntries>(move |event, window, cx| {
                let pos = event.event.position;
                let vp = window.viewport_size();
                let edge = px(2.0);
                let left_window = pos.x < edge
                    || pos.y < edge
                    || pos.x > vp.width - edge
                    || pos.y > vp.height - edge;
                if !left_window {
                    return;
                }
                let dragged = event.drag(cx).clone();
                if dragged.paths.is_empty() && dragged.archive_source.is_none() {
                    return;
                }
                let should_launch = e_ext_drag.update(cx, |this, _| {
                    if this.ole_drag_in_progress {
                        false
                    } else {
                        this.ole_drag_in_progress = true;
                        true
                    }
                });
                if !should_launch {
                    return;
                }
                cx.stop_active_drag(window);
                let e_after = e_ext_drag.clone();
                window.defer(cx, move |window, cx| {
                    let paths = if let Some((archive_path, inner_paths)) = dragged.archive_source {
                        match stage_archive_entries_for_transfer(&archive_path, &inner_paths) {
                            Ok(staged) => staged,
                            Err(err) => {
                                tracing::warn!(
                                    ?err,
                                    "failed to stage archive entries for outbound OLE drag"
                                );
                                Vec::new()
                            }
                        }
                    } else {
                        dragged.paths
                    };
                    let res = if paths.is_empty() {
                        Ok(DropEffect::None)
                    } else {
                        OleDragDropBridge::start_file_drag(&paths)
                    };
                    e_after.update(cx, |this, cx| {
                        this.ole_drag_in_progress = false;
                        match res {
                            Ok(DropEffect::Move | DropEffect::Copy | DropEffect::Link) => {
                                this.refresh_all_panes(window, cx);
                            }
                            Ok(DropEffect::None) => {
                                cx.notify();
                            }
                            Err(err) => {
                                tracing::warn!(?err, "outbound OLE DoDragDrop failed");
                                cx.notify();
                            }
                        }
                    });
                });
            })
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                move |_, window, cx| {
                    e_mouse_back.update(cx, |this, cx| {
                        if !this.has_blocking_modal() {
                            this.go_back(window, cx);
                        }
                    });
                },
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                move |_, window, cx| {
                    e_mouse_fwd.update(cx, |this, cx| {
                        if !this.has_blocking_modal() {
                            this.go_forward(window, cx);
                        }
                    });
                },
            )
            .on_action(cx.listener(Self::on_new_tab))
            .on_action(cx.listener(Self::on_close_tab))
            .on_action(cx.listener(Self::on_next_tab))
            .on_action(cx.listener(Self::on_new_window))
            .on_action(cx.listener(Self::on_focus_address_bar))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_navigate_back))
            .on_action(cx.listener(Self::on_navigate_forward))
            .on_action(cx.listener(Self::on_navigate_up))
            .on_action(cx.listener(Self::on_refresh))
            .on_action(cx.listener(Self::on_toggle_preview))
            .on_action(cx.listener(Self::on_toggle_ai_organizer))
            .on_action(cx.listener(Self::on_split_pane))
            .on_action(cx.listener(Self::on_close_split_pane))
            .on_action(cx.listener(Self::on_focus_next_pane))
            .on_action(cx.listener(Self::on_open_workspaces))
            .on_action(cx.listener(Self::on_reset_zoom))
            .on_action(cx.listener(Self::on_focus_pane_1))
            .on_action(cx.listener(Self::on_focus_pane_2))
            .on_action(cx.listener(Self::on_focus_pane_3))
            .on_action(cx.listener(Self::on_focus_pane_4))
            .on_action(cx.listener(Self::on_focus_pane_5))
            .on_action(cx.listener(Self::on_focus_pane_6))
            .on_action(cx.listener(Self::on_select_all))
            .on_action(cx.listener(Self::on_rename_selected))
            .on_action(cx.listener(Self::on_new_folder))
            .on_action(cx.listener(Self::on_undo_file_op))
            .on_action(cx.listener(Self::on_copy_selected))
            .on_action(cx.listener(Self::on_cut_selected))
            .on_action(cx.listener(Self::on_paste_clipboard))
            .on_action(cx.listener(Self::on_delete_selected))
            .on_action(cx.listener(Self::on_delete_permanent_selected))
            .on_action(cx.listener(Self::on_open_properties))
            .on_action(cx.listener(Self::on_open_selected))
            .on_action(cx.listener(Self::on_cancel_inline_edit))
            .flex()
            .flex_col()
            .bg(self.theme.bg_mica())
            .text_color(rgb(self.theme.text_primary))
            .child(titlebar)
            .child(toolbar);

        if let Some(banner) = self.render_crash_recovery_banner(&entity) {
            root = root.child(banner);
        }

        root = root.child(body).child(status_bar);

        if let Some(toast) = self.render_busy_op_toast() {
            root = root.child(toast);
        }

        if let Some(modal) = self.render_ai_payload_modal(&entity, cx) {
            root = root.child(modal);
        }

        if let Some(settings_overlay) = self.render_settings_overlay(&entity) {
            root = root.child(settings_overlay);
        }

        if let Some(ws_dropdown) = self.render_workspaces_dropdown_overlay(&entity) {
            root = root.child(ws_dropdown);
        }

        if let Some(sort_dropdown) = self.render_sort_dropdown_overlay(&entity) {
            root = root.child(sort_dropdown);
        }

        if let Some(workspaces_overlay) = self.render_workspaces_overlay(&entity) {
            root = root.child(workspaces_overlay);
        }

        if let Some(delete_overlay) = self.render_delete_confirm_overlay(&entity) {
            root = root.child(delete_overlay);
        }

        if let Some(props_overlay) = self.render_properties_overlay(&entity) {
            root = root.child(props_overlay);
        }

        if let Some(access_overlay) = self.render_access_denied_overlay(&entity) {
            root = root.child(access_overlay);
        }

        if let Some(remote_overlay) = self.render_remote_auth_overlay(&entity) {
            root = root.child(remote_overlay);
        }

        if let Some(menu) = &self.file_list.context_menu {
            let pin_state = self.context_menu_pin_target(menu).map(|(_, pinned)| pinned);
            let is_recycle_bin = matches!(
                &location,
                Location::Shell { parsing_name, .. }
                    if parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder")
            );
            let is_folder_target = menu.target_index.is_some_and(|idx| {
                if self.search_active {
                    self.search_results
                        .hits()
                        .get(idx)
                        .is_some_and(|h| h.flags.is_dir())
                } else {
                    self.pane_entries(active_pane)
                        .get(idx)
                        .is_some_and(|e| e.flags.is_dir())
                }
            });
            let is_archive_target = self.context_menu_archive_target(Some(menu)).is_some();
            let is_fs_location = matches!(location, Location::Fs(_));
            let can_run_as_admin = self
                .selected_paths()
                .first()
                .is_some_and(|p| explorer_fs::is_runnable_as_admin(p));
            let can_undo = !self.file_list.undo_stack.is_empty();
            let ctx_config = self.app_state.borrow().settings().context_menu.clone();
            let e_act = entity.clone();
            let e_dismiss = entity;
            root = root.child(render_context_menu_overlay(
                menu,
                ContextMenuProps {
                    has_selection: selected_count > 0,
                    has_clipboard,
                    search_active: self.search_active,
                    is_folder_target,
                    is_fs_location,
                    can_run_as_admin,
                    can_undo,
                    can_split_pane: self.pane_count() < MAX_SPLIT_PANES,
                    is_archive_target,
                    is_archive_view: matches!(location, Location::ZipArchive { .. }),
                    is_recycle_bin,
                    pin_state,
                    config: &ctx_config,
                    viewport: viewport_size,
                },
                self.theme,
                self.locale,
                move |action, window, cx| {
                    e_act.update(cx, |this, cx| {
                        this.handle_context_menu_action(action, window, cx);
                    });
                },
                move |_, cx| {
                    e_dismiss.update(cx, |this, cx| {
                        this.file_list.context_menu = None;
                        cx.notify();
                    });
                },
            ));
        }

        root.into_any_element()
    }
}

impl ExplorerWindow {
    /// Renders a sleek Fluent 2 floating bottom-right progress card while deleting files or
    /// emptying the Recycle Bin so the user always sees live operation feedback.
    fn render_busy_op_toast(&self) -> Option<AnyElement> {
        let op = self.busy_op.as_ref()?;
        let theme = self.theme;
        let done = op.done.load(Ordering::Relaxed);
        let label = tr(self.locale, op.label_key);
        let subtitle = if op.total > 0 {
            format!("{label} • {done} / {}", op.total)
        } else {
            label.to_owned()
        };
        #[allow(clippy::cast_precision_loss)]
        let ratio = if op.total > 0 {
            (done as f32 / op.total as f32).clamp(0.08, 1.0)
        } else {
            0.45
        };

        Some(
            div()
                .id("busy-op-toast")
                .absolute()
                .right(px(18.0))
                .bottom(px(44.0))
                .w(px(280.0))
                .p(px(12.0))
                .rounded(px(10.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border))
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(render_tinted_badge(
                            AppIcon::Trash,
                            30.0,
                            15.0,
                            theme.danger,
                            theme.dwm_dark,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .text_xs()
                                .font_semibold()
                                .text_color(rgb(theme.text_primary))
                                .child(subtitle),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(5.0))
                        .rounded(px(3.0))
                        .bg(rgb(theme.border))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(ratio))
                                .rounded(px(3.0))
                                .bg(rgb(theme.danger)),
                        ),
                )
                .into_any_element(),
        )
    }

    fn build_titlebar(
        &self,
        entity: &Entity<Self>,
        tabs: &[explorer_core::TabState],
        active_tab_index: usize,
        window: &Window,
    ) -> AnyElement {
        let e_act = entity.clone();
        let e_close = entity.clone();
        let e_new = entity.clone();
        let e_reorder = entity.clone();
        let e_ws = entity.clone();
        let badge = self.active_workspace_badge();
        render_titlebar(
            tabs,
            active_tab_index,
            badge.as_ref(),
            self.theme,
            self.locale,
            window,
            TitlebarCallbacks {
                activate: Box::new(move |tab_id, window, cx| {
                    e_act.update(cx, |this, cx| this.activate_tab(tab_id, window, cx));
                }),
                close: Box::new(move |tab_id, window, cx| {
                    e_close.update(cx, |this, cx| this.close_tab(tab_id, window, cx));
                }),
                create: Box::new(move |window, cx| {
                    e_new.update(cx, |this, cx| this.open_new_tab(window, cx));
                }),
                reorder: Box::new(move |from_index, to_index, _, cx| {
                    e_reorder.update(cx, |this, cx| this.reorder_tab(from_index, to_index, cx));
                }),
                open_workspaces: Box::new(move |_, cx| {
                    e_ws.update(cx, Self::toggle_workspaces_dropdown);
                }),
            },
        )
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::fn_params_excessive_bools,
        clippy::too_many_lines
    )]
    fn build_toolbar(
        &self,
        entity: &Entity<Self>,
        location: &Location,
        can_go_back: bool,
        can_go_forward: bool,
        can_go_up: bool,
        has_selection: bool,
        has_clipboard: bool,
        view_mode: ViewMode,
        preview_open: bool,
        ai_organizer_open: bool,
    ) -> AnyElement {
        let e_back = entity.clone();
        let e_fwd = entity.clone();
        let e_up = entity.clone();
        let e_ref = entity.clone();
        let e_nav = entity.clone();
        let e_edit = entity.clone();
        let e_pin_loc = entity.clone();
        let e_scope = entity.clone();
        let e_new_folder = entity.clone();
        let e_cut = entity.clone();
        let e_copy = entity.clone();
        let e_paste = entity.clone();
        let e_rename = entity.clone();
        let e_delete = entity.clone();
        let e_sort = entity.clone();
        let e_view = entity.clone();
        let e_split = entity.clone();
        let e_drawer = entity.clone();
        let e_settings = entity.clone();
        let (can_pin_location, location_is_pinned) = match location {
            Location::Fs(path) if !self.sidebar.is_standard_quick_access(path) => {
                (true, self.sidebar.is_pinned_folder(path))
            }
            _ => (false, false),
        };
        let pin_loc_path = match location {
            Location::Fs(path) => Some(path.clone()),
            Location::ThisPc
            | Location::Linux
            | Location::NetworkLocations
            | Location::ZipArchive { .. }
            | Location::Shell { .. }
            | Location::Remote { .. } => None,
        };
        render_toolbar(
            &ToolbarProps {
                theme: self.theme,
                locale: self.locale,
                location,
                can_go_back,
                can_go_forward,
                can_go_up,
                address_editing: self.address_editing,
                address_input: &self.address_input,
                search_input: &self.search_input,
                search_scope: self.search_scope,
                can_pin_location,
                location_is_pinned,
                has_selection,
                has_clipboard,
                view_mode,
                sort_dropdown_open: self.sort_dropdown_open,
                pane_count: self.pane_count(),
                max_panes: MAX_SPLIT_PANES,
                preview_open,
                ai_organizer_open,
            },
            ToolbarCallbacks {
                back: Box::new(move |window, cx| {
                    e_back.update(cx, |this, cx| this.go_back(window, cx));
                }),
                forward: Box::new(move |window, cx| {
                    e_fwd.update(cx, |this, cx| this.go_forward(window, cx));
                }),
                up: Box::new(move |window, cx| {
                    e_up.update(cx, |this, cx| this.go_up(window, cx));
                }),
                refresh: Box::new(move |window, cx| {
                    e_ref.update(cx, |this, cx| this.refresh_active_tab(window, cx));
                }),
                navigate: Box::new(move |dest, window, cx| {
                    e_nav.update(cx, |this, cx| this.navigate_active_tab(dest, window, cx));
                }),
                begin_address_edit: Box::new(move |window, cx| {
                    e_edit.update(cx, |this, cx| this.begin_address_edit(window, cx));
                }),
                toggle_pin_location: Box::new(move |_, cx| {
                    if let Some(path) = pin_loc_path.clone() {
                        e_pin_loc.update(cx, |this, cx| this.toggle_pin_folder(path, cx));
                    }
                }),
                toggle_search_scope: Box::new(move |window, cx| {
                    e_scope.update(cx, |this, cx| this.toggle_search_scope(window, cx));
                }),
                new_folder: Box::new(move |window, cx| {
                    e_new_folder.update(cx, |this, cx| this.create_new_folder(window, cx));
                }),
                cut: Box::new(move |window, cx| {
                    e_cut.update(cx, |this, cx| {
                        this.copy_or_cut_selected(ClipboardOp::Cut, window, cx);
                    });
                }),
                copy: Box::new(move |window, cx| {
                    e_copy.update(cx, |this, cx| {
                        this.copy_or_cut_selected(ClipboardOp::Copy, window, cx);
                    });
                }),
                paste: Box::new(move |window, cx| {
                    e_paste.update(cx, |this, cx| this.paste_clipboard(window, cx));
                }),
                rename: Box::new(move |window, cx| {
                    e_rename.update(cx, |this, cx| this.begin_inline_rename(window, cx));
                }),
                delete: Box::new(move |window, cx| {
                    e_delete.update(cx, |this, cx| this.delete_selected(false, window, cx));
                }),
                cycle_sort: Box::new(move |_, cx| {
                    e_sort.update(cx, Self::toggle_sort_dropdown);
                }),
                cycle_view: Box::new(move |_, cx| {
                    e_view.update(cx, Self::cycle_view_mode);
                }),
                add_split_pane: Box::new(move |window, cx| {
                    e_split.update(cx, |this, cx| {
                        this.add_split_pane(Location::ThisPc, window, cx);
                    });
                }),
                toggle_drawer: Box::new(move |drawer, _, cx| {
                    e_drawer.update(cx, |this, cx| this.toggle_drawer(drawer, cx));
                }),
                open_settings: Box::new(move |window, cx| {
                    e_settings.update(cx, |this, cx| this.open_settings_modal(window, cx));
                }),
            },
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Body layout threads sidebar, preview drawer sizing, extension visibility, AI drawer, and canvas width"
    )]
    fn render_body(
        &self,
        entity: &Entity<Self>,
        sidebar: AnyElement,
        preview_open: bool,
        preview_size: explorer_core::PreviewSize,
        show_file_extensions: bool,
        ai_organizer_open: bool,
        canvas_width: Pixels,
    ) -> gpui_kit::Div {
        let count = self.pane_count();
        let rows = pane_grid_rows(count);

        let content_canvas = if count == 1 {
            div()
                .flex_1()
                .h_full()
                .min_w(px(0.0))
                .rounded_tl(px(10.0))
                .border_t_1()
                .border_l_1()
                .border_color(rgb(self.theme.border))
                .bg(self.theme.bg_canvas())
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(self.render_single_pane(
                    entity,
                    0,
                    canvas_width,
                    false,
                    show_file_extensions,
                ))
        } else {
            let mut grid = div()
                .flex_1()
                .h_full()
                .min_w(px(0.0))
                .p(px(6.0))
                .gap(px(6.0))
                .rounded_tl(px(10.0))
                .border_t_1()
                .border_l_1()
                .border_color(rgb(self.theme.border))
                .bg(self.theme.bg_chrome())
                .overflow_hidden()
                .flex()
                .flex_col();

            for row_range in rows {
                let cols_in_row = row_range.len().max(1);
                #[allow(clippy::cast_precision_loss)]
                let pane_w = px((f32::from(canvas_width) / cols_in_row as f32).max(180.0));
                let mut row_div = div()
                    .flex_1()
                    .min_h(px(0.0))
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    .overflow_hidden();
                for pane_idx in row_range {
                    row_div = row_div.child(self.render_single_pane(
                        entity,
                        pane_idx,
                        pane_w,
                        true,
                        show_file_extensions,
                    ));
                }
                grid = grid.child(row_div);
            }
            grid
        };

        let mut body = div()
            .flex_1()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(sidebar)
            .child(content_canvas);

        // Both Preview and AI Organizer render simultaneously side-by-side when both are open.
        if preview_open {
            body = body.child(render_preview_drawer(
                &self.preview,
                preview_size,
                self.theme,
                self.locale,
            ));
        }
        if ai_organizer_open {
            body = body.child(self.build_ai_drawer(entity));
        }

        body
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Renders an individual explorer pane with optional split-pane header bar, landing views, and virtualized file list"
    )]
    fn render_single_pane(
        &self,
        entity: &Entity<Self>,
        pane_idx: usize,
        pane_width: Pixels,
        show_header: bool,
        show_file_extensions: bool,
    ) -> AnyElement {
        let pane_id = self.pane_id_at(pane_idx);
        let is_active = pane_idx == self.active_pane;
        let location = self.pane_location(pane_idx).unwrap_or(Location::ThisPc);
        let selection = self.pane_selection(pane_idx);
        let view_mode = self.pane_view_mode(pane_idx);
        let zoom_step = self.pane_zoom_step(pane_idx);
        let (sort_column, sort_direction) = self.pane_sort(pane_idx);
        let group_by = self.pane_group_by(pane_idx);
        let pane_search_active = self.search_active && is_active;
        let pane_fl = self.pane_file_list(pane_idx);

        let pane_content = if !pane_search_active && location == Location::ThisPc {
            self.render_this_pc_view_for_pane(entity, pane_idx, pane_id)
        } else if !pane_search_active && location == Location::Linux {
            self.render_linux_view_for_pane(entity, pane_idx, pane_id)
        } else if !pane_search_active && location == Location::NetworkLocations {
            self.render_network_locations_view_for_pane(entity, pane_idx, pane_id)
        } else {
            let dimmed_paths = self.dimmed_paths_snapshot();
            let e_clear = entity.clone();
            let e_sel = entity.clone();
            let e_marquee = entity.clone();
            let e_open = entity.clone();
            let e_ctx = entity.clone();
            let e_sort = entity.clone();
            let e_toggle_grp = entity.clone();
            let e_icon = entity.clone();
            let e_large_icon = entity.clone();
            let e_path_icon = entity.clone();
            let e_shell_icon = entity.clone();
            let e_thumb = entity.clone();
            let e_drop_folder = entity.clone();
            let e_zoom = entity.clone();
            let e_key = entity.clone();
            let e_admin = entity.clone();

            let search_root = if self.search_scope == SearchScope::ActiveFolder {
                match &location {
                    Location::Fs(path) => Some(path.as_path()),
                    Location::ThisPc
                    | Location::Linux
                    | Location::NetworkLocations
                    | Location::ZipArchive { .. }
                    | Location::Shell { .. }
                    | Location::Remote { .. } => None,
                }
            } else {
                None
            };

            render_file_list(
                pane_fl,
                &FileListRenderProps {
                    pane_idx,
                    pane_id,
                    caches: &self.render_caches,
                    location: &location,
                    entries: self.pane_entries(pane_idx),
                    shell_parsing_names: self.pane_shell_parsing_names(pane_idx),
                    interner: &self.interner,
                    selection: &selection,
                    dimmed_paths: &dimmed_paths,
                    view_mode,
                    zoom_step,
                    sort_column,
                    sort_direction,
                    group_by,
                    is_loading: self.pane_is_loading(pane_idx)
                        || (pane_search_active && self.search_loading),
                    load_error: self.pane_load_error(pane_idx),
                    load_error_is_access_denied: self.pane_load_error_is_access_denied(pane_idx),
                    show_file_extensions,
                    search_active: pane_search_active,
                    search_hits: self.search_results.hits(),
                    search_root,
                    typeahead_query: pane_fl.typeahead.active_query(),
                    viewport_width: pane_width,
                    theme: self.theme,
                    locale: self.locale,
                },
                FileListCallbacks {
                    on_clear_selection: Box::new(move |window, cx| {
                        e_clear.update(cx, |this, cx| {
                            this.clear_selection_for_pane(pane_idx, window, cx);
                        });
                    }),
                    on_select: Box::new(move |idx, ctrl, shift, window, cx| {
                        e_sel.update(cx, |this, cx| {
                            this.handle_select_entry_for_pane(
                                pane_idx, idx, ctrl, shift, window, cx,
                            );
                        });
                    }),
                    on_marquee_select: Box::new(move |indices, window, cx| {
                        e_marquee.update(cx, |this, cx| {
                            this.handle_marquee_select_for_pane(pane_idx, indices, window, cx);
                        });
                    }),
                    on_open_index: Box::new(move |idx, window, cx| {
                        e_open.update(cx, |this, cx| {
                            this.handle_open_index_for_pane(pane_idx, idx, window, cx);
                        });
                    }),
                    on_open_context_menu: Box::new(move |idx, pos, shift, window, cx| {
                        e_ctx.update(cx, |this, cx| {
                            this.open_context_menu_for_pane(pane_idx, idx, pos, shift, window, cx);
                        });
                    }),
                    on_sort_column: Box::new(move |col, _, cx| {
                        e_sort.update(cx, |this, cx| {
                            this.sort_by_column_for_pane(pane_idx, col, cx);
                        });
                    }),
                    on_toggle_group: Box::new(move |group_id, _, cx| {
                        e_toggle_grp.update(cx, |this, cx| {
                            this.toggle_pane_group_collapsed(pane_idx, group_id, cx);
                        });
                    }),
                    on_request_icon: Box::new(move |ext_id, ext, is_dir, cx| {
                        e_icon.update(cx, |this, cx| {
                            this.render_caches
                                .ensure_icon_requested(ext_id, ext, is_dir, cx);
                        });
                    }),
                    on_request_large_icon: Box::new(move |ext_id, ext, is_dir, cx| {
                        e_large_icon.update(cx, |this, cx| {
                            this.render_caches
                                .ensure_large_icon_requested(ext_id, ext, is_dir, cx);
                        });
                    }),
                    on_request_path_icon: Box::new(move |path, flags, cx| {
                        e_path_icon.update(cx, |this, cx| {
                            this.render_caches
                                .ensure_path_icon_requested(path, flags, cx);
                        });
                    }),
                    on_request_shell_icon: Box::new(move |parsing_name, cx| {
                        e_shell_icon.update(cx, |this, cx| {
                            this.render_caches
                                .ensure_shell_icon_requested(parsing_name, cx);
                        });
                    }),
                    on_request_thumbnail: Box::new(move |path, flags, cx| {
                        e_thumb.update(cx, |this, cx| {
                            this.render_caches
                                .ensure_thumbnail_requested(path, flags, cx);
                        });
                    }),
                    on_drop_into_folder: Box::new(move |dst_dir, dragged, is_copy, window, cx| {
                        e_drop_folder.update(cx, |this, cx| {
                            this.handle_dropped_entries(dst_dir, dragged, is_copy, window, cx);
                        });
                    }),
                    on_zoom_delta: Box::new(move |delta, _, cx| {
                        e_zoom.update(cx, |this, cx| {
                            this.adjust_pane_zoom(pane_idx, delta, cx);
                        });
                    }),
                    on_key_down: Box::new(move |event, window, cx| {
                        e_key.update(cx, |this, cx| {
                            this.handle_pane_key_down(pane_idx, pane_width, event, window, cx);
                        });
                    }),
                    on_open_as_admin: Box::new(move |window, cx| {
                        e_admin.update(cx, |this, cx| {
                            this.open_access_denied_for_pane(pane_idx, window, cx);
                        });
                    }),
                },
            )
        };

        if !show_header {
            return pane_content;
        }

        let (loc_icon, loc_color) = location_icon_and_color(&location);
        let pane_title = tab_title(&location, self.locale);
        let can_up = location != Location::ThisPc;
        let e_focus = entity.clone();
        let e_up = entity.clone();
        let e_close = entity.clone();

        let mut header = div()
            .id(("pane-header", pane_id))
            .h(px(30.0))
            .w_full()
            .px(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .border_b_1()
            .border_color(rgb(if is_active {
                self.theme.accent
            } else {
                self.theme.border_subtle
            }))
            .bg(if is_active {
                self.theme.selection_bg()
            } else {
                self.theme.bg_toolbar()
            })
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                e_focus.update(cx, |this, cx| {
                    this.focus_pane(pane_idx, window, cx);
                });
            })
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(if is_active {
                                rgb(self.theme.accent)
                            } else {
                                self.theme.bg_input()
                            })
                            .text_xs()
                            .font_semibold()
                            .text_color(rgb(if is_active {
                                if self.theme.dwm_dark {
                                    0x000F_172A
                                } else {
                                    0x00FF_FFFF
                                }
                            } else {
                                self.theme.text_muted
                            }))
                            .child(format!("{}", pane_idx + 1)),
                    )
                    .child(render_icon(loc_icon, 13.0, loc_color))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_xs()
                            .font_medium()
                            .text_color(rgb(if is_active {
                                self.theme.text_primary
                            } else {
                                self.theme.text_secondary
                            }))
                            .child(pane_title),
                    ),
            );

        let mut controls = div().flex().flex_row().items_center().gap(px(2.0));
        if can_up {
            controls = controls.child(
                div()
                    .id(("pane-up", pane_id))
                    .w(px(22.0))
                    .h(px(22.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(self.theme.hover_bg()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        e_up.update(cx, |this, cx| this.go_up_pane(pane_idx, window, cx));
                    })
                    .child(render_icon(
                        AppIcon::ArrowUp,
                        12.0,
                        self.theme.text_secondary,
                    )),
            );
        }
        controls = controls.child(
            div()
                .id(("pane-close", pane_id))
                .w(px(22.0))
                .h(px(22.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(self.theme.danger_hover_bg()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    e_close.update(cx, |this, cx| this.close_split_pane(pane_idx, window, cx));
                })
                .child(render_icon(AppIcon::Close, 11.0, self.theme.text_secondary)),
        );
        header = header.child(controls);

        let e_activate = entity.clone();
        div()
            .id(("split-pane-shell", pane_id))
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .h_full()
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(if is_active {
                self.theme.accent
            } else {
                self.theme.border
            }))
            .bg(self.theme.bg_canvas())
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                e_activate.update(cx, |this, cx| {
                    if this.active_pane != pane_idx {
                        this.focus_pane(pane_idx, window, cx);
                    }
                });
            })
            .child(header)
            .child(pane_content)
            .into_any_element()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Home / This PC dashboard renders Quick Access cards, Drive cards, Linux distros, and Network cards"
    )]
    fn render_this_pc_view_for_pane(
        &self,
        entity: &Entity<Self>,
        pane_idx: usize,
        pane_id: u64,
    ) -> AnyElement {
        let theme = self.theme;
        let locale = self.locale;
        let id_base = pane_id.saturating_mul(1000);

        let mut qa_grid = div().flex().flex_row().flex_wrap().gap(px(12.0));
        for (idx, (kind, path)) in self.sidebar.quick_access.iter().enumerate() {
            let target = Location::Fs(path.clone());
            let label = quick_access_label(*kind, locale);
            let (icon, color) = quick_access_icon_and_color(*kind);
            let path_caption = path.file_name().map_or_else(
                || path.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let e_nav = entity.clone();

            qa_grid = qa_grid.child(
                div()
                    .id(("this-pc-qa-card", id_base + idx as u64))
                    .w(px(214.0))
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .hover(|s| s.bg(theme.bg_card_hover()).border_color(rgb(theme.border)))
                    .on_click(move |_, window, cx| {
                        e_nav.update(cx, |this, cx| {
                            this.navigate_pane(pane_idx, target.clone(), window, cx);
                        });
                    })
                    .child(render_tinted_badge(icon, 38.0, 19.0, color, theme.dwm_dark))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(rgb(theme.text_primary))
                                    .truncate()
                                    .child(label),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
                                    .truncate()
                                    .child(path_caption),
                            ),
                    ),
            );
        }
        for (idx, path) in self.sidebar.pinned_folders.iter().enumerate() {
            let target = Location::Fs(path.clone());
            let label = path.file_name().map_or_else(
                || path.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let path_caption = path.to_string_lossy().into_owned();
            let e_nav = entity.clone();

            qa_grid = qa_grid.child(
                div()
                    .id(("this-pc-pin-card", id_base + idx as u64))
                    .w(px(214.0))
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .hover(|s| s.bg(theme.bg_card_hover()).border_color(rgb(theme.border)))
                    .on_click(move |_, window, cx| {
                        e_nav.update(cx, |this, cx| {
                            this.navigate_pane(pane_idx, target.clone(), window, cx);
                        });
                    })
                    .child(render_tinted_badge(
                        AppIcon::Folder,
                        38.0,
                        19.0,
                        palette::FOLDER,
                        theme.dwm_dark,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(rgb(theme.text_primary))
                                    .truncate()
                                    .child(label),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
                                    .truncate()
                                    .child(path_caption),
                            ),
                    )
                    .child(render_icon(AppIcon::Pin, 13.0, theme.accent)),
            );
        }

        let mut drives_grid = div().flex().flex_row().flex_wrap().gap(px(14.0));
        for (idx, drive) in self.sidebar.drives.iter().enumerate() {
            let target = Location::Fs(drive.root.clone());
            let root_str = drive.root.to_string_lossy();
            let short_root = root_str.trim_end_matches('\\').to_owned();
            let display_name = if drive.label.is_empty() {
                if drive.kind == DriveKind::Removable {
                    tr(locale, TextKey::RemovableDrive).to_owned()
                } else {
                    tr(locale, TextKey::DriveLocal).to_owned()
                }
            } else {
                drive.label.to_string()
            };
            let drive_icon = if drive.kind == DriveKind::Removable {
                AppIcon::Usb
            } else {
                AppIcon::HardDrive
            };

            #[allow(clippy::cast_precision_loss)]
            let used_ratio = if drive.total_bytes > 0 {
                let used = drive.total_bytes.saturating_sub(drive.free_bytes);
                (used as f32 / drive.total_bytes as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let used_pct = (used_ratio * 100.0).round() as u32;
            let bar_color = crate::ui_shared::drive_usage_color(used_ratio);
            let pct_color = crate::ui_shared::drive_pct_color(used_ratio, theme);

            let free_text = format_bytes(drive.free_bytes, locale);
            let total_text = format_bytes(drive.total_bytes, locale);
            let subtitle = format!(
                "{free_text} {} / {total_text}",
                tr(locale, TextKey::DriveFree)
            );
            let e_nav = entity.clone();

            drives_grid = drives_grid.child(
                div()
                    .id(("this-pc-drive-card", id_base + idx as u64))
                    .w(px(286.0))
                    .p(px(14.0))
                    .rounded(px(10.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(14.0))
                    .hover(|s| s.bg(theme.bg_card_hover()).border_color(rgb(theme.border)))
                    .on_click(move |_, window, cx| {
                        e_nav.update(cx, |this, cx| {
                            this.navigate_pane(pane_idx, target.clone(), window, cx);
                        });
                    })
                    .child(render_tinted_badge(
                        drive_icon,
                        44.0,
                        22.0,
                        bar_color,
                        theme.dwm_dark,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_semibold()
                                                    .text_color(rgb(theme.text_primary))
                                                    .truncate()
                                                    .child(display_name),
                                            )
                                            .child(
                                                div()
                                                    .px(px(5.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(theme.bg_input())
                                                    .border_1()
                                                    .border_color(rgb(theme.border_subtle))
                                                    .text_xs()
                                                    .text_color(rgb(theme.text_secondary))
                                                    .child(short_root),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(rgb(pct_color))
                                            .child(format!("{used_pct}%")),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(6.0))
                                    .rounded(px(3.0))
                                    .bg(rgb(theme.border))
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(used_ratio))
                                            .rounded(px(3.0))
                                            .bg(rgb(bar_color)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text_muted))
                                    .child(subtitle),
                            ),
                    ),
            );
        }

        let mut page = div()
            .id(("this-pc-landing", pane_id))
            .flex_1()
            .h_full()
            .p(px(24.0))
            .flex()
            .flex_col()
            .gap(px(24.0))
            .overflow_y_scroll();

        if !self.sidebar.quick_access.is_empty() || !self.sidebar.pinned_folders.is_empty() {
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(rgb(theme.text_primary))
                            .child(tr(locale, TextKey::QuickAccess)),
                    )
                    .child(qa_grid),
            );
        }

        page = page.child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(rgb(theme.text_primary))
                        .child(tr(locale, TextKey::ThisPc)),
                )
                .child(drives_grid),
        );

        if !self.sidebar.portable_devices.is_empty() {
            let mut dev_grid = div().flex().flex_row().flex_wrap().gap(px(14.0));
            for (idx, dev) in self.sidebar.portable_devices.iter().enumerate() {
                let target = Location::Shell {
                    parsing_name: dev.parsing_name.clone(),
                    display_name: dev.name.clone(),
                };
                let dev_name = dev.name.to_string();
                let e_nav = entity.clone();
                dev_grid = dev_grid.child(
                    div()
                        .id(("this-pc-portable-card", id_base + idx as u64))
                        .w(px(268.0))
                        .p(px(14.0))
                        .rounded(px(10.0))
                        .bg(theme.bg_card())
                        .border_1()
                        .border_color(rgb(theme.border_subtle))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .hover(|s| s.bg(theme.bg_card_hover()).border_color(rgb(theme.border)))
                        .on_click(move |_, window, cx| {
                            e_nav.update(cx, |this, cx| {
                                this.navigate_pane(pane_idx, target.clone(), window, cx);
                            });
                        })
                        .child(render_tinted_badge(
                            AppIcon::Smartphone,
                            42.0,
                            20.0,
                            palette::NETWORK,
                            theme.dwm_dark,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .text_color(rgb(theme.text_primary))
                                        .truncate()
                                        .child(dev_name),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .truncate()
                                        .child(tr(locale, TextKey::PortableDevice)),
                                ),
                        ),
                );
            }
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(rgb(theme.text_primary))
                            .child(tr(locale, TextKey::PortableDevices)),
                    )
                    .child(dev_grid),
            );
        }

        if !self.sidebar.network_locations.is_empty() {
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(rgb(theme.text_primary))
                            .child(tr(locale, TextKey::NetworkLocations)),
                    )
                    .child(self.render_network_location_cards(entity, pane_idx, id_base)),
            );
        }

        page.into_any_element()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Dedicated Linux / WSL landing page composes header badge, empty state, and interactive distro cards"
    )]
    fn render_linux_view_for_pane(
        &self,
        entity: &Entity<Self>,
        pane_idx: usize,
        pane_id: u64,
    ) -> AnyElement {
        let theme = self.theme;
        let locale = self.locale;
        let id_base = pane_id.saturating_mul(1000);

        let mut page = div()
            .id(("linux-landing", pane_id))
            .flex_1()
            .h_full()
            .p(px(24.0))
            .flex()
            .flex_col()
            .gap(px(18.0))
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(render_tinted_badge(
                        AppIcon::Linux,
                        36.0,
                        18.0,
                        palette::LINUX,
                        theme.dwm_dark,
                    ))
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .text_color(rgb(theme.text_primary))
                            .child(tr(locale, TextKey::WslDistributions)),
                    ),
            );

        if self.sidebar.wsl_distros.is_empty() {
            page = page.child(
                div()
                    .p(px(20.0))
                    .rounded(px(10.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .text_sm()
                    .text_color(rgb(theme.text_secondary))
                    .child(tr(locale, TextKey::LinuxEmptyHint)),
            );
        } else {
            let mut grid = div().flex().flex_row().flex_wrap().gap(px(14.0));
            for (idx, distro) in self.sidebar.wsl_distros.iter().enumerate() {
                let target = Location::Fs(distro.unc_root.clone());
                let name = distro.name.to_string();
                let unc_caption = distro.unc_root.to_string_lossy().into_owned();
                let version_badge = format!("WSL {}", distro.version);
                let e_nav = entity.clone();

                grid = grid.child(
                    div()
                        .id(("linux-distro-card", id_base + idx as u64))
                        .w(px(290.0))
                        .p(px(14.0))
                        .rounded(px(10.0))
                        .bg(theme.bg_card())
                        .border_1()
                        .border_color(rgb(theme.border_subtle))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .hover(|s| s.bg(theme.bg_card_hover()).border_color(rgb(theme.border)))
                        .on_click(move |_, window, cx| {
                            e_nav.update(cx, |this, cx| {
                                this.navigate_pane(pane_idx, target.clone(), window, cx);
                            });
                        })
                        .child(render_tinted_badge(
                            AppIcon::Linux,
                            42.0,
                            20.0,
                            palette::LINUX,
                            theme.dwm_dark,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .text_color(rgb(theme.text_primary))
                                                .truncate()
                                                .child(name),
                                        )
                                        .child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(theme.bg_input())
                                                .border_1()
                                                .border_color(rgb(theme.border_subtle))
                                                .text_xs()
                                                .text_color(rgb(palette::LINUX))
                                                .child(version_badge),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .truncate()
                                        .child(unc_caption),
                                ),
                        ),
                );
            }
            page = page.child(grid);
        }

        page.into_any_element()
    }

    fn render_network_locations_view_for_pane(
        &self,
        entity: &Entity<Self>,
        pane_idx: usize,
        pane_id: u64,
    ) -> AnyElement {
        let theme = self.theme;
        let locale = self.locale;
        let id_base = pane_id.saturating_mul(1000);

        let mut page = div()
            .id(("netloc-landing", pane_id))
            .flex_1()
            .h_full()
            .p(px(24.0))
            .flex()
            .flex_col()
            .gap(px(18.0))
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(render_tinted_badge(
                        AppIcon::Network,
                        36.0,
                        18.0,
                        palette::NETWORK,
                        theme.dwm_dark,
                    ))
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .text_color(rgb(theme.text_primary))
                            .child(tr(locale, TextKey::NetworkLocations)),
                    ),
            );

        if self.sidebar.network_locations.is_empty() {
            page = page.child(
                div()
                    .p(px(20.0))
                    .rounded(px(10.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .text_sm()
                    .text_color(rgb(theme.text_secondary))
                    .child(tr(locale, TextKey::NetworkLocationsEmpty)),
            );
        } else {
            page = page.child(self.render_network_location_cards(entity, pane_idx, id_base));
        }

        page.into_any_element()
    }

    fn render_network_location_cards(
        &self,
        entity: &Entity<Self>,
        pane_idx: usize,
        id_base: u64,
    ) -> gpui_kit::Div {
        let theme = self.theme;
        let mut net_grid = div().flex().flex_row().flex_wrap().gap(px(12.0));
        for (idx, loc) in self.sidebar.network_locations.iter().enumerate() {
            let is_fs = loc.is_fs_path;
            let target_str = loc.target.clone();
            let name_label = loc.name.to_string();
            let e_nav = entity.clone();

            let mut text_col = div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(rgb(theme.text_primary))
                        .truncate()
                        .child(name_label),
                );
            if is_fs {
                text_col = text_col.child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .truncate()
                        .child(target_str.clone()),
                );
            }

            let name_for_nav = loc.name.clone();
            net_grid = net_grid.child(
                div()
                    .id(("this-pc-net-card", id_base + idx as u64))
                    .w(px(276.0))
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .hover(|s| s.bg(theme.bg_card_hover()).border_color(rgb(theme.border)))
                    .on_click(move |_, window, cx| {
                        let dest = if is_fs {
                            Location::Fs(PathBuf::from(&target_str))
                        } else {
                            Location::Shell {
                                parsing_name: target_str.clone(),
                                display_name: name_for_nav.clone(),
                            }
                        };
                        e_nav.update(cx, |this, cx| {
                            this.navigate_pane(pane_idx, dest, window, cx);
                        });
                    })
                    .child(render_tinted_badge(
                        AppIcon::Network,
                        38.0,
                        18.0,
                        palette::NETWORK,
                        theme.dwm_dark,
                    ))
                    .child(text_col),
            );
        }
        net_grid
    }
}
