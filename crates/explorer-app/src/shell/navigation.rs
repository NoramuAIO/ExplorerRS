//! Navigation, tab management, Ctrl+Wheel smooth zoom, independent Preview & AI Organizer
//! drawers, live combined selection size calculation, action handlers, and keyboard type-ahead.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{TryRecvError as CrossbeamTryRecvError, unbounded};
use explorer_core::{
    ClipboardOp, CloseTabOutcome, GroupBy, RightDrawer, SortColumn, SortDirection, TabId, TabState,
    TextKey, ViewMode, tr,
};
use explorer_fs::{
    Location, QuickAccessKind, clear_network_discovery_cache, clear_wsl_cache,
    is_recycle_bin_disk_path,
};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    ParentElement, Pixels, ScrollStrategy, StatefulInteractiveElement, Styled, TaskExt, Window,
    deferred, div, px, rgb,
};

use crate::ai_drawer::{AiDrawerStage, UiAction};
use crate::file_list::{
    CancelInlineEdit, CopySelected, CutSelected, DeletePermanentSelected, DeleteSelected,
    NewFolder, OpenProperties, OpenSelected, PasteClipboard, RenameSelected, SelectAll, UndoFileOp,
    ZOOM_STEP_DETAILS, ZOOM_STEP_MAX, compute_grid_columns_for_tile, default_zoom_step_for_view,
    zoom_step_metrics,
};
use crate::icons::{AppIcon, render_icon};
use crate::properties_modal::{SizeProgress, compute_recursive_size};
use crate::status_bar::SelectionSizeSummary;
use crate::theme::FluentTheme;
use crate::titlebar::{
    CloseSplitPane, CloseTab, FocusAddressBar, FocusNextPane, FocusPane1, FocusPane2, FocusPane3,
    FocusPane4, FocusPane5, FocusPane6, FocusSearch, NavigateBack, NavigateForward, NavigateUp,
    NewTab, NewWindow, NextTab, OpenWorkspaces, Refresh, ResetZoom, SplitPane as SplitPaneAction,
    ToggleAiOrganizer, TogglePreview,
};
use crate::toolbar::location_display_string;
use crate::ui_shared::divider_line;
use crate::win32_chrome::apply_mica_alt_to_window;

use super::{ExplorerWindow, SavedTabSplit, open_explorer_window};

impl ExplorerWindow {
    fn active_tab_id(&self) -> Option<TabId> {
        let state = self.app_state.borrow();
        state
            .window(self.window_id)
            .and_then(|w| w.active_tab())
            .map(TabState::id)
    }

    /// Saves the currently visible split panes under the outgoing active tab's [`TabId`] so
    /// switching tabs or opening a fresh tab keeps each tab's split layout independent.
    pub(super) fn stash_current_tab_splits(&mut self) {
        if let Some(cur_id) = self.active_tab_id() {
            let panes = std::mem::take(&mut self.extra_panes);
            if panes.is_empty() {
                self.tab_splits.remove(&cur_id);
            } else {
                self.tab_splits.insert(
                    cur_id,
                    SavedTabSplit {
                        extra_panes: panes,
                        active_pane: self.active_pane,
                    },
                );
            }
        }
        self.active_pane = 0;
    }

    /// Restores any previously saved split panes belonging to `tab_id` (or resets to 1 clean pane).
    pub(super) fn restore_tab_splits(&mut self, tab_id: TabId) {
        if let Some(saved) = self.tab_splits.remove(&tab_id) {
            self.extra_panes = saved.extra_panes;
            self.active_pane = saved.active_pane.min(self.pane_count().saturating_sub(1));
        } else {
            self.extra_panes.clear();
            self.active_pane = 0;
        }
    }

    pub(super) fn open_tab_at(
        &mut self,
        loc: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stash_current_tab_splits();
        let dest = self.sanitize_navigation_location(loc);
        let opened = {
            let mut state = self.app_state.borrow_mut();
            state.open_tab_in_window(self.window_id, dest).is_ok()
        };
        if opened {
            self.extra_panes.clear();
            self.active_pane = 0;
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    pub(super) fn refresh_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pref = self.app_state.borrow().settings().theme;
        let next = FluentTheme::for_preference(pref);
        if next != self.theme {
            self.theme = next;
            next.sync_gpui_theme(cx);
            if let Err(err) = apply_mica_alt_to_window(window, next.dwm_dark) {
                tracing::debug!(?err, "failed to update Mica Alt dark mode");
            }
            cx.notify();
        }
    }

    /// Defensively converts any raw `C:\$Recycle.Bin\...` or virtual `::{...}` / `shell:...` path
    /// that might arrive inside `Location::Fs` into its proper `Location::Shell` representation so
    /// Win32 `FindFirstFileExW` is never invoked on virtual namespaces and `$R...` Recycle Bin
    /// internals are never exposed.
    pub(super) fn sanitize_navigation_location(&self, dest: Location) -> Location {
        match dest {
            Location::Fs(ref path) => {
                if is_recycle_bin_disk_path(path) {
                    return Location::Shell {
                        parsing_name: "shell:RecycleBinFolder".to_owned(),
                        display_name: CompactString::from(tr(self.locale, TextKey::RecycleBin)),
                    };
                }
                let raw = path.to_string_lossy();
                if raw.starts_with("::") || raw.starts_with("shell:") {
                    return Location::Shell {
                        parsing_name: raw.into_owned(),
                        display_name: CompactString::new(path.to_string_lossy().as_ref()),
                    };
                }
                dest
            }
            other => other,
        }
    }

    pub(super) fn navigate_active_tab(
        &mut self,
        dest: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigate_pane(self.active_pane, dest, window, cx);
    }

    pub(super) fn navigate_pane(
        &mut self,
        pane_idx: usize,
        dest: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        let dest = self.sanitize_navigation_location(dest);
        self.active_pane = pane_idx;
        let changed = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            let Some(win) = state.window_mut(self.window_id) else {
                return;
            };
            let Some(tab) = win.active_tab_mut() else {
                return;
            };
            let before = tab.generation();
            tab.navigate(dest);
            tab.generation() != before
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            let before = p.tab.generation();
            p.tab.navigate(dest);
            p.tab.generation() != before
        } else {
            false
        };
        if changed {
            self.address_editing = false;
            self.start_pane_directory_load(pane_idx, false, window, cx);
        } else {
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
            cx.notify();
        }
    }

    pub(super) fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let changed = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
                .is_some_and(TabState::go_back)
        } else {
            self.extra_panes
                .get_mut(pane_idx - 1)
                .is_some_and(|p| p.tab.go_back())
        };
        if changed {
            self.address_editing = false;
            self.start_pane_directory_load(pane_idx, false, window, cx);
        }
    }

    pub(super) fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let changed = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
                .is_some_and(TabState::go_forward)
        } else {
            self.extra_panes
                .get_mut(pane_idx - 1)
                .is_some_and(|p| p.tab.go_forward())
        };
        if changed {
            self.address_editing = false;
            self.start_pane_directory_load(pane_idx, false, window, cx);
        }
    }

    pub(super) fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.go_up_pane(self.active_pane, window, cx);
    }

    pub(super) fn go_up_pane(
        &mut self,
        pane_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.active_pane = pane_idx;
        let changed = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
                .is_some_and(TabState::go_up)
        } else {
            self.extra_panes
                .get_mut(pane_idx - 1)
                .is_some_and(|p| p.tab.go_up())
        };
        if changed {
            self.address_editing = false;
            self.start_pane_directory_load(pane_idx, false, window, cx);
        }
    }

    pub(super) fn refresh_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Explicit user refresh (`F5` / Refresh button) clears discovery caches and refreshes
        // drives, USB/OTG portable devices, and every visible pane.
        clear_network_discovery_cache();
        clear_wsl_cache();
        Self::spawn_sidebar_refresh(window, cx);
        let count = self.pane_count();
        for pidx in 0..count {
            self.refresh_pane_inner(pidx, false, window, cx);
        }
    }

    pub(super) fn refresh_pane_background(
        &mut self,
        pane_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preserve_search = self.search_active && pane_idx == self.active_pane;
        self.refresh_pane_inner(pane_idx, preserve_search, window, cx);
    }

    fn refresh_pane_inner(
        &mut self,
        pane_idx: usize,
        preserve_search: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.next_generation();
            }
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.tab.next_generation();
        } else {
            return;
        }
        self.start_pane_directory_load(pane_idx, preserve_search, window, cx);
    }

    pub(super) fn activate_tab(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab_id() == Some(tab_id) {
            return;
        }
        self.stash_current_tab_splits();
        let ok = {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .is_some_and(|w| w.activate_tab(tab_id).is_ok())
        };
        if ok {
            self.restore_tab_splits(tab_id);
            self.address_editing = false;
            let view_mode = self.pane_view_mode(0);
            self.file_list.zoom_step = default_zoom_step_for_view(view_mode);
            self.start_directory_load(window, cx);
        }
    }

    pub(super) fn close_tab(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let closing_active = self.active_tab_id() == Some(tab_id);
        let mut stale_watchers = Vec::new();
        if closing_active {
            for mut p in self.extra_panes.drain(..) {
                if let Some(w) = p.watcher.take() {
                    stale_watchers.push(w);
                }
            }
            self.active_pane = 0;
        } else if let Some(saved) = self.tab_splits.remove(&tab_id) {
            for mut p in saved.extra_panes {
                if let Some(w) = p.watcher.take() {
                    stale_watchers.push(w);
                }
            }
        }
        if !stale_watchers.is_empty() {
            cx.background_executor()
                .spawn(async move { drop(stale_watchers) })
                .detach();
        }

        let outcome = {
            let mut state = self.app_state.borrow_mut();
            let Some(win) = state.window_mut(self.window_id) else {
                return;
            };
            win.close_tab(tab_id)
        };
        match outcome {
            Ok(CloseTabOutcome::WindowShouldClose) => {
                let _ = self.app_state.borrow_mut().close_window(self.window_id);
                window.remove_window();
            }
            Ok(CloseTabOutcome::TabClosed) => {
                if let Some(next_id) = self.active_tab_id() {
                    self.restore_tab_splits(next_id);
                }
                self.address_editing = false;
                self.start_directory_load(window, cx);
            }
            Err(err) => {
                tracing::debug!(?err, "failed to close tab");
            }
        }
    }

    pub(super) fn open_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stash_current_tab_splits();
        let ok = {
            let mut state = self.app_state.borrow_mut();
            state
                .open_tab_in_window(self.window_id, Location::ThisPc)
                .is_ok()
        };
        if ok {
            self.extra_panes.clear();
            self.active_pane = 0;
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    pub(super) fn reorder_tab(
        &mut self,
        from_index: usize,
        to_index: usize,
        cx: &mut Context<Self>,
    ) {
        let moved = {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .is_some_and(|w| w.move_tab(from_index, to_index))
        };
        if moved {
            cx.notify();
        }
    }

    pub(super) fn begin_address_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current_text = self
            .active_location()
            .map(|loc| location_display_string(&loc, self.locale))
            .unwrap_or_default();
        self.address_editing = true;
        self.address_input.update(cx, |input, cx| {
            input.set_value(current_text, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn toggle_sort_dropdown(&mut self, cx: &mut Context<Self>) {
        self.sort_dropdown_open = !self.sort_dropdown_open;
        if self.sort_dropdown_open {
            self.workspaces_dropdown_open = false;
            self.file_list.context_menu = None;
        }
        cx.notify();
    }

    pub(super) fn set_pane_sort_column(&mut self, col: SortColumn, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        if col == SortColumn::Random {
            self.sort_seed = self.sort_seed.wrapping_add(1).max(1);
        }
        let dir = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            if tab.sort_column != col && col == SortColumn::Modified {
                tab.sort_direction = SortDirection::Descending;
            }
            tab.sort_column = col;
            tab.clear_selection();
            tab.sort_direction
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            if p.tab.sort_column != col && col == SortColumn::Modified {
                p.tab.sort_direction = SortDirection::Descending;
            }
            p.tab.sort_column = col;
            p.tab.clear_selection();
            p.tab.sort_direction
        } else {
            return;
        };
        let fl = self.pane_file_list_mut(pane_idx);
        fl.selection_anchor = None;
        fl.renaming_index = None;
        fl.rename_error = None;
        fl.typeahead.clear();
        self.file_list.context_menu = None;
        self.sort_pane_entries(pane_idx, col, dir);
        self.sync_preview(cx);
        cx.notify();
    }

    pub(super) fn set_pane_sort_direction(&mut self, dir: SortDirection, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let col = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            tab.sort_direction = dir;
            tab.clear_selection();
            tab.sort_column
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.tab.sort_direction = dir;
            p.tab.clear_selection();
            p.tab.sort_column
        } else {
            return;
        };
        let fl = self.pane_file_list_mut(pane_idx);
        fl.selection_anchor = None;
        fl.typeahead.clear();
        self.sort_pane_entries(pane_idx, col, dir);
        self.sync_preview(cx);
        cx.notify();
    }

    pub(super) fn set_pane_group_by(&mut self, group_by: GroupBy, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let (col, dir) = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            tab.group_by = group_by;
            tab.clear_selection();
            (tab.sort_column, tab.sort_direction)
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.tab.group_by = group_by;
            p.tab.clear_selection();
            (p.tab.sort_column, p.tab.sort_direction)
        } else {
            return;
        };
        let fl = self.pane_file_list_mut(pane_idx);
        fl.collapsed_groups.clear();
        fl.grouped_grid_layout.set((0, 0, 0));
        fl.selection_anchor = None;
        fl.typeahead.clear();
        self.sort_pane_entries(pane_idx, col, dir);
        self.sync_preview(cx);
        cx.notify();
    }

    pub(super) fn toggle_pane_group_collapsed(
        &mut self,
        pane_idx: usize,
        group_id: CompactString,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        let fl = self.pane_file_list_mut(pane_idx);
        if !fl.collapsed_groups.remove(&group_id) {
            fl.collapsed_groups.insert(group_id);
        }
        fl.grouped_grid_layout.set((0, 0, 0));
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Renders Fluent 2 Windows 11 Sort & Group dropdown popover with column, direction, random reshuffle, and Group By options"
    )]
    pub(super) fn render_sort_dropdown_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        if !self.sort_dropdown_open {
            return None;
        }
        let theme = self.theme;
        let locale = self.locale;
        let (cur_col, cur_dir) = self.pane_sort(self.active_pane);
        let cur_group = self.pane_group_by(self.active_pane);

        let e_bg_l = entity.clone();
        let e_bg_r = entity.clone();

        let make_item = |id: &'static str, label: &'static str, active: bool, on_pick: UiAction| {
            let mut row = div()
                .id(id)
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .hover(|s| s.bg(theme.hover_bg()))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    on_pick(window, cx);
                })
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(rgb(if active {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        }))
                        .child(label),
                );
            if active {
                row = row.bg(theme.selection_bg()).child(
                    div()
                        .w(px(6.0))
                        .h(px(6.0))
                        .rounded(px(3.0))
                        .bg(rgb(theme.accent)),
                );
            }
            row
        };

        let mut menu = div()
            .id("sort-dropdown-menu")
            .absolute()
            .top(px(136.0))
            .left(px(300.0))
            .w(px(236.0))
            .p(px(6.0))
            .rounded(px(10.0))
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .px(px(10.0))
                    .py(px(3.0))
                    .text_xs()
                    .font_semibold()
                    .text_color(rgb(theme.text_muted))
                    .child(tr(locale, TextKey::Sort)),
            );

        for (id, key, col) in [
            (
                "sort-col-mod",
                TextKey::ColumnModified,
                SortColumn::Modified,
            ),
            ("sort-col-name", TextKey::ColumnName, SortColumn::Name),
            ("sort-col-kind", TextKey::ColumnKind, SortColumn::Kind),
            ("sort-col-size", TextKey::ColumnSize, SortColumn::Size),
            ("sort-col-rand", TextKey::SortRandom, SortColumn::Random),
        ] {
            let e_c = entity.clone();
            menu = menu.child(make_item(
                id,
                tr(locale, key),
                cur_col == col,
                Box::new(move |_, cx| {
                    e_c.update(cx, |this, cx| {
                        this.set_pane_sort_column(col, cx);
                    });
                }),
            ));
        }

        if cur_col == SortColumn::Random {
            let e_shuf = entity.clone();
            menu = menu.child(
                div()
                    .id("sort-reshuffle")
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .text_xs()
                    .font_medium()
                    .text_color(rgb(theme.accent))
                    .hover(|s| s.bg(theme.hover_bg()))
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        e_shuf.update(cx, |this, cx| {
                            this.set_pane_sort_column(SortColumn::Random, cx);
                        });
                    })
                    .child(render_icon(AppIcon::Refresh, 12.0, theme.accent))
                    .child(tr(locale, TextKey::ReshuffleRandom)),
            );
        } else {
            menu = menu.child(divider_line(theme));
            for (id, key, dir) in [
                (
                    "sort-dir-desc",
                    TextKey::SortDescending,
                    SortDirection::Descending,
                ),
                (
                    "sort-dir-asc",
                    TextKey::SortAscending,
                    SortDirection::Ascending,
                ),
            ] {
                let e_d = entity.clone();
                menu = menu.child(make_item(
                    id,
                    tr(locale, key),
                    cur_dir == dir,
                    Box::new(move |_, cx| {
                        e_d.update(cx, |this, cx| {
                            this.set_pane_sort_direction(dir, cx);
                        });
                    }),
                ));
            }
        }

        menu = menu.child(divider_line(theme)).child(
            div()
                .px(px(10.0))
                .py(px(3.0))
                .text_xs()
                .font_semibold()
                .text_color(rgb(theme.text_muted))
                .child(tr(locale, TextKey::GroupByTitle)),
        );

        for (id, key, grp) in [
            (
                "grp-by-date",
                TextKey::GroupByDateShort,
                GroupBy::DateModified,
            ),
            ("grp-by-none", TextKey::GroupByNone, GroupBy::None),
            ("grp-by-name", TextKey::ColumnName, GroupBy::Name),
            ("grp-by-kind", TextKey::ColumnKind, GroupBy::Kind),
            ("grp-by-size", TextKey::ColumnSize, GroupBy::Size),
        ] {
            let e_g = entity.clone();
            menu = menu.child(make_item(
                id,
                tr(locale, key),
                cur_group == grp,
                Box::new(move |_, cx| {
                    e_g.update(cx, |this, cx| {
                        this.set_pane_group_by(grp, cx);
                    });
                }),
            ));
        }

        Some(
            deferred(
                div()
                    .id("sort-dropdown-backdrop")
                    .occlude()
                    .absolute()
                    .inset_0()
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        e_bg_l.update(cx, |this, cx| {
                            this.sort_dropdown_open = false;
                            cx.notify();
                        });
                    })
                    .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                        cx.stop_propagation();
                        e_bg_r.update(cx, |this, cx| {
                            this.sort_dropdown_open = false;
                            cx.notify();
                        });
                    })
                    .child(menu),
            )
            .with_priority(3)
            .into_any_element(),
        )
    }

    pub(super) fn cycle_view_mode(&mut self, cx: &mut Context<Self>) {
        let next = match self.pane_view_mode(self.active_pane) {
            ViewMode::Details => ViewMode::List,
            ViewMode::List => ViewMode::LargeIcons,
            ViewMode::LargeIcons => ViewMode::Details,
        };
        self.set_view_mode(next, cx);
    }

    pub(super) fn set_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        self.pane_file_list_mut(pane_idx).zoom_step = default_zoom_step_for_view(mode);
        if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            tab.view_mode = mode;
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.tab.view_mode = mode;
        }
        cx.notify();
    }

    /// Smoothly steps a pane's icon/view zoom level up or down via `Ctrl + Mouse Wheel`,
    /// transitioning seamlessly across List -> Details -> Small/Medium/Large/Extra Large Icons.
    pub(super) fn adjust_pane_zoom(&mut self, pane_idx: usize, delta: i8, cx: &mut Context<Self>) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.active_pane = pane_idx;
        let current = self.pane_file_list(pane_idx).zoom_step;
        let next = if delta > 0 {
            current
                .saturating_add(delta.unsigned_abs())
                .min(ZOOM_STEP_MAX)
        } else {
            current.saturating_sub(delta.unsigned_abs())
        };
        if next == current {
            return;
        }
        self.pane_file_list_mut(pane_idx).zoom_step = next;
        let next_mode = zoom_step_metrics(next).view_mode;
        if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.view_mode = next_mode;
            }
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.tab.view_mode = next_mode;
        }
        cx.notify();
    }

    pub(super) fn reset_pane_zoom(&mut self, pane_idx: usize, cx: &mut Context<Self>) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.pane_file_list_mut(pane_idx).zoom_step = ZOOM_STEP_DETAILS;
        if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.view_mode = ViewMode::Details;
            }
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.tab.view_mode = ViewMode::Details;
        }
        cx.notify();
    }

    /// Toggles Preview or AI Organizer independently so both drawers can stay open side-by-side.
    pub(super) fn toggle_drawer(&mut self, drawer: RightDrawer, cx: &mut Context<Self>) {
        let ai_now_open = {
            let mut state = self.app_state.borrow_mut();
            let Some(win) = state.window_mut(self.window_id) else {
                return;
            };
            win.toggle_drawer(drawer);
            drawer == RightDrawer::AiOrganizer && win.is_ai_organizer_open()
        };
        if ai_now_open {
            self.prepare_ai_drawer_roots(None);
        }
        self.sync_preview(cx);
        cx.notify();
    }

    pub(super) fn open_ai_organizer_for(
        &mut self,
        explicit_dir: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        {
            let mut state = self.app_state.borrow_mut();
            let Some(win) = state.window_mut(self.window_id) else {
                return;
            };
            win.set_ai_organizer_open(true);
        }
        self.prepare_ai_drawer_roots(explicit_dir);
        self.sync_preview(cx);
        cx.notify();
    }

    pub(super) fn prepare_ai_drawer_roots(&mut self, explicit_dir: Option<PathBuf>) {
        let settings = self.app_state.borrow().settings().clone();
        let active_dir = self.active_location().and_then(|loc| match loc {
            Location::Fs(p) => Some(p),
            _ => None,
        });
        self.ai_drawer.seed_from_settings(&settings);

        let fallback_downloads = self
            .sidebar
            .quick_access
            .iter()
            .find(|(kind, _)| *kind == QuickAccessKind::Downloads)
            .map(|(_, path)| path.clone());
        let chosen = explicit_dir.or(active_dir);

        if let Some(dir) = chosen {
            if matches!(
                self.ai_drawer.stage,
                AiDrawerStage::Idle | AiDrawerStage::Done(_) | AiDrawerStage::Error(_)
            ) {
                self.ai_drawer.stage = AiDrawerStage::Idle;
                self.ai_drawer.source_roots = vec![dir.clone()];
                self.ai_drawer.allowed_target_roots = vec![dir];
            } else {
                self.ai_drawer.ensure_default_roots(Some(dir.as_path()));
            }
        } else {
            self.ai_drawer
                .ensure_default_roots(fallback_downloads.as_deref());
        }

        if let Ok(txs) = self.journal_store.list_recent() {
            self.ai_drawer.recent_transactions = txs;
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Synchronizes preview drawer across search hits, local FS, virtual Shell, ZipArchive, and Remote locations"
    )]
    pub(super) fn sync_preview(&mut self, cx: &mut Context<Self>) {
        let is_preview_open = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .is_some_and(explorer_core::WindowState::is_preview_open)
        };
        if !is_preview_open {
            self.preview.clear();
            return;
        }
        let pane_idx = self.active_pane;
        let Some(location) = self.pane_location(pane_idx) else {
            self.preview.clear();
            return;
        };
        let first_selected = self.pane_selection(pane_idx).first().copied();

        if self.search_active {
            let Some(hit) =
                first_selected.and_then(|idx| self.search_results.hits().get(idx).cloned())
            else {
                self.preview.clear();
                return;
            };
            let ext_id = if hit.flags.is_dir() {
                explorer_fs::ExtId::NONE
            } else {
                hit.path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map_or(explorer_fs::ExtId::NONE, |e| self.interner.intern(e))
            };
            let entry = explorer_fs::FileEntry {
                name: hit.name,
                name_fold: CompactString::default(),
                ext_id,
                size: hit.size,
                modified_ns: hit.modified_ns,
                created_ns: hit.modified_ns,
                flags: hit.flags,
            };
            if crate::windows_settings_search::is_windows_settings_uri(&hit.path) {
                self.preview.set_summary_only(hit.path, &entry);
                return;
            }
            let preview_size = self.app_state.borrow().settings().preview_size;
            self.preview.request_preview(
                hit.path,
                entry,
                preview_size,
                Arc::clone(&self.services.thumbnail_cache),
                Arc::clone(&self.services.icon_cache),
                cx,
            );
            return;
        }

        let Some(entry) =
            first_selected.and_then(|idx| self.pane_entries(pane_idx).get(idx).cloned())
        else {
            self.preview.clear();
            return;
        };

        let preview_size = self.app_state.borrow().settings().preview_size;
        match location {
            Location::Fs(dir) => {
                let path = dir.join(entry.name.as_str());
                self.preview.request_preview(
                    path,
                    entry,
                    preview_size,
                    Arc::clone(&self.services.thumbnail_cache),
                    Arc::clone(&self.services.icon_cache),
                    cx,
                );
            }
            Location::ThisPc | Location::Linux | Location::NetworkLocations => {
                self.preview.clear();
            }
            Location::Shell { parsing_name, .. } => {
                let virtual_path = PathBuf::from(parsing_name).join(entry.name.as_str());
                self.preview.set_summary_only(virtual_path, &entry);
            }
            Location::ZipArchive {
                archive_path,
                inner_dir,
            } => {
                let virtual_path = if inner_dir.is_empty() {
                    archive_path.join(entry.name.as_str())
                } else {
                    archive_path
                        .join(inner_dir.as_str())
                        .join(entry.name.as_str())
                };
                self.preview.set_summary_only(virtual_path, &entry);
            }
            Location::Remote {
                scheme,
                host,
                port,
                username,
                path,
            } => {
                let uri = explorer_fs::format_remote_uri(
                    scheme,
                    &host,
                    port,
                    username.as_deref().unwrap_or(""),
                    &path,
                );
                self.preview
                    .set_summary_only(PathBuf::from(format!("{uri}/{}", entry.name)), &entry);
            }
        }
    }

    /// Computes live combined byte size across all selected files and folders for the status bar,
    /// spawning a cancellable background walk whenever any selected item is a local directory.
    #[expect(
        clippy::too_many_lines,
        reason = "Collects immediate file sizes and streams cancellable recursive folder walks for combined selection readout"
    )]
    pub(super) fn sync_selection_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prev) = self.selection_size_cancel.take() {
            prev.store(true, Ordering::Release);
        }
        self.selection_size_gen = self.selection_size_gen.wrapping_add(1);
        let size_gen = self.selection_size_gen;

        let pane_idx = self.active_pane;
        let sel = self.pane_selection(pane_idx);
        if sel.is_empty() {
            self.selection_size_summary = SelectionSizeSummary::default();
            return;
        }

        let mut immediate_bytes: u64 = 0;
        let mut dir_roots: Vec<PathBuf> = Vec::new();
        let mut has_size = false;

        if self.search_active {
            let hits = self.search_results.hits();
            for &idx in &sel {
                if let Some(hit) = hits.get(idx) {
                    has_size = true;
                    if hit.flags.is_dir() {
                        dir_roots.push(hit.path.clone());
                    } else {
                        immediate_bytes = immediate_bytes.saturating_add(hit.size);
                    }
                }
            }
        } else {
            let entries = self.pane_entries(pane_idx);
            let fs_dir = match self.pane_location(pane_idx) {
                Some(Location::Fs(dir)) => Some(dir),
                _ => None,
            };
            for &idx in &sel {
                if let Some(entry) = entries.get(idx) {
                    if entry.flags.is_dir() {
                        if let Some(ref dir) = fs_dir {
                            has_size = true;
                            dir_roots.push(dir.join(entry.name.as_str()));
                        }
                    } else {
                        has_size = true;
                        immediate_bytes = immediate_bytes.saturating_add(entry.size);
                    }
                }
            }
        }

        if dir_roots.is_empty() {
            self.selection_size_summary = SelectionSizeSummary {
                total_bytes: immediate_bytes,
                calculating: false,
                has_size,
            };
            return;
        }

        self.selection_size_summary = SelectionSizeSummary {
            total_bytes: immediate_bytes,
            calculating: true,
            has_size: true,
        };

        let cancel = Arc::new(AtomicBool::new(false));
        self.selection_size_cancel = Some(Arc::clone(&cancel));
        let (tx, rx) = unbounded::<SizeProgress>();
        let cancel_bg = Arc::clone(&cancel);
        let _ = std::thread::Builder::new()
            .name(format!("explorer-sel-size-{size_gen}"))
            .spawn(move || {
                compute_recursive_size(dir_roots, &cancel_bg, &tx);
            });

        cx.spawn_in(window, async move |this, cx| {
            loop {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                let mut latest = None;
                let mut disconnected = false;
                loop {
                    match rx.try_recv() {
                        Ok(p) => latest = Some(p),
                        Err(CrossbeamTryRecvError::Empty) => break,
                        Err(CrossbeamTryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
                if let Some(p) = latest {
                    let ok = this
                        .update(cx, |view, cx| {
                            if view.selection_size_gen != size_gen {
                                return;
                            }
                            view.selection_size_summary = SelectionSizeSummary {
                                total_bytes: immediate_bytes.saturating_add(p.total_bytes),
                                calculating: !p.done,
                                has_size: true,
                            };
                            cx.notify();
                        })
                        .is_ok();
                    if !ok || p.done {
                        break;
                    }
                }
                if disconnected {
                    let _ = this.update(cx, |view, cx| {
                        if view.selection_size_gen == size_gen {
                            view.selection_size_summary.calculating = false;
                            cx.notify();
                        }
                    });
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
            }
        })
        .detach();
    }

    pub(super) fn has_blocking_modal(&self) -> bool {
        self.properties_modal.is_some()
            || self.pending_delete.is_some()
            || self.settings_modal.is_open
            || self.workspaces_modal.is_open
            || self.workspaces_dropdown_open
            || self.sort_dropdown_open
            || self.access_denied_modal.is_some()
            || self.remote_modal.is_some()
            || self.ai_drawer.payload_preview_open
    }

    // Action handlers
    pub(super) fn on_new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        self.open_new_tab(window, cx);
    }

    pub(super) fn on_close_tab(
        &mut self,
        _: &CloseTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_id = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map(TabState::id)
        };
        if let Some(id) = active_id {
            self.close_tab(id, window, cx);
        }
    }

    pub(super) fn on_next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        let next_id = {
            let state = self.app_state.borrow();
            let Some(win) = state.window(self.window_id) else {
                return;
            };
            let tabs = win.tabs();
            if tabs.len() <= 1 {
                return;
            }
            let next_idx = (win.active_tab_index() + 1) % tabs.len();
            Some(tabs[next_idx].id())
        };
        if let Some(id) = next_id {
            self.activate_tab(id, window, cx);
        }
    }

    pub(super) fn on_new_window(&mut self, _: &NewWindow, _: &mut Window, cx: &mut Context<Self>) {
        let new_win_id = self.app_state.borrow_mut().open_window(Location::ThisPc);
        let app_state = Rc::clone(&self.app_state);
        let registry = Rc::clone(&self.registry);
        let services = self.services.clone();
        open_explorer_window(app_state, registry, services, new_win_id, cx).detach_and_log_err(cx);
    }

    pub(super) fn on_focus_address_bar(
        &mut self,
        _: &FocusAddressBar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_address_edit(window, cx);
    }

    pub(super) fn on_focus_search(
        &mut self,
        _: &FocusSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_input.update(cx, |input, cx| {
            input.focus(window, cx);
        });
    }

    pub(super) fn on_navigate_back(
        &mut self,
        _: &NavigateBack,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_back(window, cx);
    }

    pub(super) fn on_navigate_forward(
        &mut self,
        _: &NavigateForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_forward(window, cx);
    }

    pub(super) fn on_navigate_up(
        &mut self,
        _: &NavigateUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_up(window, cx);
    }

    pub(super) fn on_refresh(&mut self, _: &Refresh, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_active_tab(window, cx);
    }

    pub(super) fn on_toggle_preview(
        &mut self,
        _: &TogglePreview,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_drawer(RightDrawer::Preview, cx);
    }

    pub(super) fn on_toggle_ai_organizer(
        &mut self,
        _: &ToggleAiOrganizer,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_drawer(RightDrawer::AiOrganizer, cx);
    }

    pub(super) fn on_split_pane(
        &mut self,
        _: &SplitPaneAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_split_pane(Location::ThisPc, window, cx);
    }

    pub(super) fn on_close_split_pane(
        &mut self,
        _: &CloseSplitPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_split_pane(self.active_pane, window, cx);
    }

    pub(super) fn on_focus_next_pane(
        &mut self,
        _: &FocusNextPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.pane_count();
        if count > 1 {
            let next = (self.active_pane + 1) % count;
            self.focus_pane(next, window, cx);
        }
    }

    pub(super) fn on_open_workspaces(
        &mut self,
        _: &OpenWorkspaces,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_workspaces_modal(window, cx);
    }

    pub(super) fn on_reset_zoom(&mut self, _: &ResetZoom, _: &mut Window, cx: &mut Context<Self>) {
        self.reset_pane_zoom(self.active_pane, cx);
    }

    pub(super) fn on_focus_pane_1(
        &mut self,
        _: &FocusPane1,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(0, window, cx);
    }

    pub(super) fn on_focus_pane_2(
        &mut self,
        _: &FocusPane2,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(1, window, cx);
    }

    pub(super) fn on_focus_pane_3(
        &mut self,
        _: &FocusPane3,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(2, window, cx);
    }

    pub(super) fn on_focus_pane_4(
        &mut self,
        _: &FocusPane4,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(3, window, cx);
    }

    pub(super) fn on_focus_pane_5(
        &mut self,
        _: &FocusPane5,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(4, window, cx);
    }

    pub(super) fn on_focus_pane_6(
        &mut self,
        _: &FocusPane6,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(5, window, cx);
    }

    pub(super) fn on_select_all(
        &mut self,
        _: &SelectAll,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane_idx = self.active_pane;
        let count = if self.search_active {
            self.search_results.hits().len()
        } else {
            self.pane_entries(pane_idx).len()
        };
        self.set_pane_selection(pane_idx, 0..count);
        self.sync_preview(cx);
        self.sync_selection_size(window, cx);
        cx.notify();
    }

    pub(super) fn on_rename_selected(
        &mut self,
        _: &RenameSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_inline_rename(window, cx);
    }

    pub(super) fn on_new_folder(
        &mut self,
        _: &NewFolder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.create_new_folder(window, cx);
    }

    pub(super) fn on_undo_file_op(
        &mut self,
        _: &UndoFileOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.undo_last_op(window, cx);
    }

    pub(super) fn on_copy_selected(
        &mut self,
        _: &CopySelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.copy_or_cut_selected(ClipboardOp::Copy, window, cx);
    }

    pub(super) fn on_cut_selected(
        &mut self,
        _: &CutSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.copy_or_cut_selected(ClipboardOp::Cut, window, cx);
    }

    pub(super) fn on_paste_clipboard(
        &mut self,
        _: &PasteClipboard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.paste_clipboard(window, cx);
    }

    pub(super) fn on_delete_selected(
        &mut self,
        _: &DeleteSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_selected(false, window, cx);
    }

    pub(super) fn on_delete_permanent_selected(
        &mut self,
        _: &DeletePermanentSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_selected(true, window, cx);
    }

    pub(super) fn on_open_properties(
        &mut self,
        _: &OpenProperties,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_properties_selected(window, cx);
    }

    pub(super) fn on_open_selected(
        &mut self,
        _: &OpenSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_blocking_modal() {
            if self.pending_delete.is_some() {
                self.execute_confirmed_delete(window, cx);
            }
            return;
        }
        let pane_idx = self.active_pane;
        if self.pane_file_list(pane_idx).renaming_index.is_some() {
            return;
        }
        let primary = self.pane_selection(pane_idx).first().copied();
        if let Some(idx) = primary {
            self.handle_open_index_for_pane(pane_idx, idx, window, cx);
        }
    }

    pub(super) fn on_cancel_inline_edit(
        &mut self,
        _: &CancelInlineEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane_idx = self.active_pane;
        if self.access_denied_modal.is_some() {
            self.access_denied_modal = None;
            cx.notify();
            return;
        }
        if self.sort_dropdown_open {
            self.sort_dropdown_open = false;
            cx.notify();
            return;
        }
        if self.workspaces_dropdown_open {
            self.workspaces_dropdown_open = false;
            cx.notify();
            return;
        }
        if self.workspaces_modal.is_open {
            self.workspaces_modal.is_open = false;
            cx.notify();
            return;
        }
        if self.settings_modal.is_open {
            if self.settings_modal.recording_shortcut.is_some() {
                self.settings_modal.recording_shortcut = None;
            } else {
                self.settings_modal.is_open = false;
            }
            cx.notify();
            return;
        }
        if self.ai_drawer.payload_preview_open {
            self.ai_drawer.payload_preview_open = false;
            cx.notify();
            return;
        }
        if self.properties_modal.is_some() {
            self.properties_modal = None;
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
            cx.notify();
            return;
        }
        if self.pending_delete.is_some() {
            self.pending_delete = None;
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
            cx.notify();
            return;
        }
        if self.address_editing {
            self.address_editing = false;
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
            cx.notify();
            return;
        }
        if self.file_list.context_menu.is_some() {
            self.file_list.context_menu = None;
            cx.notify();
            return;
        }
        if self.pane_file_list(pane_idx).renaming_index.is_some() {
            self.cancel_inline_rename(window, cx);
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
            return;
        }
        if self
            .pane_file_list(pane_idx)
            .typeahead
            .active_query()
            .is_some()
        {
            self.pane_file_list_mut(pane_idx).typeahead.clear();
            cx.notify();
            return;
        }
        if self.search_active {
            self.search_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            self.clear_search(cx);
        }
        let focus = self.pane_file_list(pane_idx).focus_handle.clone();
        window.focus(&focus, cx);
    }

    /// Handles incremental keyboard type-ahead jump (e.g. pressing `'s'` jumps straight to the
    /// nearest file/folder starting with `'s'`, cycling on repeat and narrowing on multi-char
    /// input) as well as Arrow / Home / End selection navigation with automatic scrolling.
    #[expect(
        clippy::too_many_lines,
        reason = "Handles arrow/home/end navigation and Turkish-aware incremental type-ahead jump with grid/list scroll"
    )]
    pub(super) fn handle_pane_key_down(
        &mut self,
        pane_idx: usize,
        pane_width: Pixels,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count()
            || self.has_blocking_modal()
            || self.address_editing
            || self.pane_file_list(pane_idx).renaming_index.is_some()
        {
            return;
        }
        self.active_pane = pane_idx;
        if event.keystroke.key.eq_ignore_ascii_case("f5") {
            self.refresh_active_tab(window, cx);
            return;
        }
        let is_search = self.search_active && pane_idx == self.active_pane;
        let count = if is_search {
            self.search_results.hits().len()
        } else {
            self.pane_entries(pane_idx).len()
        };
        if count == 0 {
            return;
        }

        let mods = &event.keystroke.modifiers;
        let has_cmd_mod = mods.control || mods.alt || mods.platform || mods.function;
        let view_mode = self.pane_view_mode(pane_idx);
        let metrics = zoom_step_metrics(self.pane_zoom_step(pane_idx).max(2));
        let grid_cols = if !is_search && view_mode == ViewMode::LargeIcons {
            compute_grid_columns_for_tile(f32::from(pane_width), metrics.tile_width)
        } else {
            1
        };
        let current = self.pane_selection(pane_idx).first().copied();

        if !has_cmd_mod {
            let nav_target = match event.keystroke.key.as_str() {
                "down" => Some(current.map_or(0, |c| (c + grid_cols).min(count - 1))),
                "up" => Some(current.map_or(0, |c| c.saturating_sub(grid_cols))),
                "right" if grid_cols > 1 => Some(current.map_or(0, |c| (c + 1).min(count - 1))),
                "left" if grid_cols > 1 => Some(current.map_or(0, |c| c.saturating_sub(1))),
                "home" => Some(0),
                "end" => Some(count - 1),
                _ => None,
            };
            if let Some(target_idx) = nav_target {
                self.pane_file_list_mut(pane_idx).typeahead.clear();
                self.select_and_scroll_pane_item(
                    pane_idx, target_idx, grid_cols, mods.shift, window, cx,
                );
                return;
            }
        }

        if has_cmd_mod {
            return;
        }

        let typed_ch = event
            .keystroke
            .key_char
            .as_deref()
            .and_then(|s| {
                let mut chars = s.chars();
                let ch = chars.next()?;
                if chars.next().is_none() && !ch.is_control() {
                    Some(ch)
                } else {
                    None
                }
            })
            .or_else(|| {
                let mut chars = event.keystroke.key.chars();
                let ch = chars.next()?;
                if chars.next().is_none() && ch.is_alphanumeric() {
                    Some(ch)
                } else {
                    None
                }
            });

        let Some(ch) = typed_ch else {
            return;
        };
        if ch.is_whitespace()
            && self
                .pane_file_list(pane_idx)
                .typeahead
                .active_query()
                .is_none()
        {
            return;
        }

        let now = Instant::now();
        let pane_id = self.pane_id_at(pane_idx);
        let (matched, seq) = if is_search {
            let hits = Arc::clone(self.search_results.hits());
            let fl = self.pane_file_list_mut(pane_idx);
            let m = fl.typeahead.push_char(ch, now, current, hits.len(), |i| {
                hits.get(i).map(|h| h.name.as_str())
            });
            (m, fl.typeahead.seq())
        } else {
            let entries = Arc::clone(self.pane_entries(pane_idx));
            let fl = self.pane_file_list_mut(pane_idx);
            let m = fl
                .typeahead
                .push_char(ch, now, current, entries.len(), |i| {
                    entries.get(i).map(|e| e.name.as_str())
                });
            (m, fl.typeahead.seq())
        };

        if let Some(target_idx) = matched {
            self.select_and_scroll_pane_item(pane_idx, target_idx, grid_cols, false, window, cx);
        } else {
            cx.notify();
        }

        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(950))
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Some(pidx) = view.pane_index_by_id(pane_id)
                    && view.pane_file_list(pidx).typeahead.seq() == seq
                {
                    view.pane_file_list_mut(pidx).typeahead.clear();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn select_and_scroll_pane_item(
        &mut self,
        pane_idx: usize,
        target_idx: usize,
        grid_cols: usize,
        extend_shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.file_list.context_menu = None;
        if extend_shift {
            let anchor = self
                .pane_file_list(pane_idx)
                .selection_anchor
                .unwrap_or(target_idx);
            let (start, end) = if anchor <= target_idx {
                (anchor, target_idx)
            } else {
                (target_idx, anchor)
            };
            self.set_pane_selection(pane_idx, start..=end);
        } else {
            self.set_pane_selection(pane_idx, std::iter::once(target_idx));
            self.pane_file_list_mut(pane_idx).selection_anchor = Some(target_idx);
        }
        let scroll_row = if grid_cols > 1 {
            target_idx / grid_cols
        } else {
            target_idx
        };
        self.pane_file_list(pane_idx)
            .scroll_handle
            .scroll_to_item(scroll_row, ScrollStrategy::Nearest);
        let focus = self.pane_file_list(pane_idx).focus_handle.clone();
        window.focus(&focus, cx);
        self.sync_preview(cx);
        self.sync_selection_size(window, cx);
        cx.notify();
    }
}
