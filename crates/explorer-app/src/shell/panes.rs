//! Split-pane lifecycle (1..=6 simultaneous panes), pane state accessors, Win32 directory
//! streaming, archive listing, virtual Shell namespace streaming, and `DirWatcher` wiring.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use compact_str::CompactString;
use crossbeam_channel::{TryRecvError as CrossbeamTryRecvError, unbounded};
use explorer_core::{
    GroupBy, SortColumn, SortDirection, TabId, TabState, ViewMode, sort_and_group_entries_by_key,
};
use explorer_fs::{
    DirChunk, DirWatcher, FileEntry, Location, ReadOptions, RemoteError, ShellEntry, WatchEvent,
    list_archive_dir, list_remote_dir, local_utc_offset_secs, stream_directory,
    stream_shell_namespace,
};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{AppContext, Context, Subscription, Window, point, px};

use crate::file_list::{FileListState, default_zoom_step_for_view};
use crate::remote_modal::RemoteAuthModalState;

use super::ExplorerWindow;

/// Maximum number of simultaneous folders open in split-pane view (`1..=6`).
pub const MAX_SPLIT_PANES: usize = 6;

fn current_unix_secs() -> i64 {
    i64::try_from(explorer_core::current_unix_epoch_s()).unwrap_or(0)
}

/// Independent split-pane state (panes `2..=6`) alongside the primary active-tab pane.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent async directory loading, access-denied, and watcher rescan flags per split pane"
)]
pub(super) struct SplitPane {
    pub(super) id: u64,
    pub(super) tab: TabState,
    pub(super) entries: Arc<Vec<FileEntry>>,
    pub(super) shell_parsing_names: Arc<HashMap<CompactString, String>>,
    pub(super) shell_entry_parsing_by_index: Vec<String>,
    pub(super) loaded_location: Option<Location>,
    pub(super) watcher: Option<DirWatcher>,
    pub(super) watcher_path: Option<PathBuf>,
    pub(super) watcher_gen: Arc<AtomicU64>,
    pub(super) scan_gen: Arc<AtomicU64>,
    pub(super) is_loading: bool,
    pub(super) load_error: Option<String>,
    pub(super) load_error_is_access_denied: bool,
    pub(super) pending_refresh: bool,
    pub(super) rescan_after_load: bool,
    pub(super) file_list: FileListState,
    pub(super) _rename_sub: Subscription,
}

/// Computes the balanced tiling grid row ranges for `1..=6` simultaneous split panes:
/// - 1: `[0..1]` (1×1)
/// - 2: `[0..2]` (1×2)
/// - 3: `[0..3]` (1×3)
/// - 4: `[0..2, 2..4]` (2×2)
/// - 5: `[0..3, 3..5]` (3 top + 2 bottom)
/// - 6: `[0..3, 3..6]` (2×3)
#[must_use]
pub fn pane_grid_rows(pane_count: usize) -> Vec<std::ops::Range<usize>> {
    let clamped = pane_count.clamp(1, MAX_SPLIT_PANES);
    let mut rows = Vec::with_capacity(2);
    match clamped {
        1..=3 => rows.push(0..clamped),
        4 => {
            rows.push(0..2);
            rows.push(2..4);
        }
        5 => {
            rows.push(0..3);
            rows.push(3..5);
        }
        _ => {
            rows.push(0..3);
            rows.push(3..clamped);
        }
    }
    rows
}

impl ExplorerWindow {
    /// Returns the total number of open split panes (`1..=MAX_SPLIT_PANES`).
    #[must_use]
    pub fn pane_count(&self) -> usize {
        1 + self.extra_panes.len()
    }

    pub(super) fn pane_id_at(&self, pane_idx: usize) -> u64 {
        if pane_idx == 0 {
            0
        } else {
            self.extra_panes.get(pane_idx - 1).map_or(0, |p| p.id)
        }
    }

    pub(super) fn pane_index_by_id(&self, pane_id: u64) -> Option<usize> {
        if pane_id == 0 {
            Some(0)
        } else {
            self.extra_panes
                .iter()
                .position(|p| p.id == pane_id)
                .map(|i| i + 1)
        }
    }

    pub(super) fn pane_location(&self, pane_idx: usize) -> Option<Location> {
        if pane_idx == 0 {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map(|t| t.location().clone())
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map(|p| p.tab.location().clone())
        }
    }

    pub(super) fn pane_entries(&self, pane_idx: usize) -> &Arc<Vec<FileEntry>> {
        if pane_idx == 0 {
            &self.entries
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or(&self.entries, |p| &p.entries)
        }
    }

    pub(super) fn pane_entries_mut(&mut self, pane_idx: usize) -> &mut Arc<Vec<FileEntry>> {
        if pane_idx == 0 {
            &mut self.entries
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            &mut p.entries
        } else {
            &mut self.entries
        }
    }

    pub(super) fn pane_shell_parsing_names(
        &self,
        pane_idx: usize,
    ) -> &Arc<HashMap<CompactString, String>> {
        if pane_idx == 0 {
            &self.shell_parsing_names
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or(&self.shell_parsing_names, |p| &p.shell_parsing_names)
        }
    }

    /// Resolves the exact Windows Shell `parsing_name` for row `entry_idx` in `pane_idx`,
    /// avoiding display-name collisions when multiple Recycle Bin items share identical names.
    pub(super) fn pane_shell_parsing_at(
        &self,
        pane_idx: usize,
        entry_idx: usize,
    ) -> Option<String> {
        let by_idx = if pane_idx == 0 {
            &self.shell_entry_parsing_by_index
        } else {
            &self
                .extra_panes
                .get(pane_idx - 1)?
                .shell_entry_parsing_by_index
        };
        if let Some(p) = by_idx.get(entry_idx)
            && !p.is_empty()
        {
            return Some(p.clone());
        }
        let entry = self.pane_entries(pane_idx).get(entry_idx)?;
        self.pane_shell_parsing_names(pane_idx)
            .get(&entry.name)
            .cloned()
    }

    /// Sorts and groups `pane_idx`'s entries according to `(col, dir, group_by)`, keeping per-row
    /// Shell parsing names in exact 1-to-1 alignment when viewing virtual Shell namespaces.
    pub(super) fn sort_pane_entries(
        &mut self,
        pane_idx: usize,
        col: SortColumn,
        dir: SortDirection,
    ) {
        let group_by = self.pane_group_by(pane_idx);
        let interner = Arc::clone(&self.interner);
        let seed = self.sort_seed;
        let now_unix = current_unix_secs();
        let tz_offset = local_utc_offset_secs();
        let has_by_idx = if pane_idx == 0 {
            self.shell_entry_parsing_by_index.len() == self.entries.len()
                && !self.shell_entry_parsing_by_index.is_empty()
        } else {
            self.extra_panes.get(pane_idx - 1).is_some_and(|p| {
                p.shell_entry_parsing_by_index.len() == p.entries.len()
                    && !p.shell_entry_parsing_by_index.is_empty()
            })
        };

        if has_by_idx {
            let entries_vec = Arc::unwrap_or_clone(std::mem::take(self.pane_entries_mut(pane_idx)));
            let parsing_vec = if pane_idx == 0 {
                std::mem::take(&mut self.shell_entry_parsing_by_index)
            } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                std::mem::take(&mut p.shell_entry_parsing_by_index)
            } else {
                Vec::new()
            };
            let mut paired: Vec<(FileEntry, String)> =
                entries_vec.into_iter().zip(parsing_vec).collect();
            sort_and_group_entries_by_key(
                &mut paired,
                |item| &item.0,
                col,
                dir,
                group_by,
                true,
                &interner,
                seed,
                now_unix,
                tz_offset,
            );
            let (sorted_entries, sorted_parsing): (Vec<FileEntry>, Vec<String>) =
                paired.into_iter().unzip();
            *self.pane_entries_mut(pane_idx) = Arc::new(sorted_entries);
            if pane_idx == 0 {
                self.shell_entry_parsing_by_index = sorted_parsing;
            } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                p.shell_entry_parsing_by_index = sorted_parsing;
            }
        } else {
            let entries = Arc::make_mut(self.pane_entries_mut(pane_idx));
            sort_and_group_entries_by_key(
                entries,
                |e| e,
                col,
                dir,
                group_by,
                true,
                &interner,
                seed,
                now_unix,
                tz_offset,
            );
        }
    }

    pub(super) fn pane_group_by(&self, pane_idx: usize) -> GroupBy {
        if pane_idx == 0 {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map_or(state.settings().default_group_by, |t| t.group_by)
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or(GroupBy::DateModified, |p| p.tab.group_by)
        }
    }

    pub(super) fn pane_watcher_gen(&self, pane_idx: usize) -> Arc<AtomicU64> {
        if pane_idx == 0 {
            Arc::clone(&self.watcher_gen)
        } else {
            self.extra_panes.get(pane_idx - 1).map_or_else(
                || Arc::clone(&self.watcher_gen),
                |p| Arc::clone(&p.watcher_gen),
            )
        }
    }

    /// Applies updated default sort & grouping preferences live to all open panes.
    pub(super) fn apply_sort_and_group_to_all_panes(
        &mut self,
        col: SortColumn,
        dir: SortDirection,
        group_by: GroupBy,
        cx: &mut Context<Self>,
    ) {
        if col == SortColumn::Random {
            self.sort_seed = self.sort_seed.wrapping_add(1).max(1);
        }
        {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.sort_column = col;
                tab.sort_direction = dir;
                tab.group_by = group_by;
                tab.clear_selection();
            }
        }
        for p in &mut self.extra_panes {
            p.tab.sort_column = col;
            p.tab.sort_direction = dir;
            p.tab.group_by = group_by;
            p.tab.clear_selection();
        }
        let count = self.pane_count();
        for pidx in 0..count {
            self.pane_file_list_mut(pidx).collapsed_groups.clear();
            self.sort_pane_entries(pidx, col, dir);
        }
        self.sync_preview(cx);
        cx.notify();
    }

    /// Removes permanently deleted Recycle Bin entries in place across all open Recycle Bin panes
    /// for instant 0ms UI feedback without forcing a full COM re-enumeration.
    pub(super) fn remove_shell_entries_by_parsing(&mut self, deleted: &HashSet<String>) {
        if deleted.is_empty() {
            return;
        }
        let deleted_lower: HashSet<String> =
            deleted.iter().map(|s| s.to_ascii_lowercase()).collect();
        let pane_count = self.pane_count();
        for pidx in 0..pane_count {
            let is_shell = matches!(self.pane_location(pidx), Some(Location::Shell { .. }));
            if !is_shell {
                continue;
            }
            let old_entries = Arc::unwrap_or_clone(std::mem::take(self.pane_entries_mut(pidx)));
            let old_by_idx = if pidx == 0 {
                std::mem::take(&mut self.shell_entry_parsing_by_index)
            } else if let Some(p) = self.extra_panes.get_mut(pidx - 1) {
                std::mem::take(&mut p.shell_entry_parsing_by_index)
            } else {
                Vec::new()
            };
            let old_map = Arc::clone(self.pane_shell_parsing_names(pidx));

            let mut new_entries = Vec::with_capacity(old_entries.len());
            let mut new_by_idx = Vec::with_capacity(old_by_idx.len());
            let mut new_map: HashMap<CompactString, String> =
                HashMap::with_capacity(old_entries.len());

            for (i, entry) in old_entries.into_iter().enumerate() {
                let parsing = old_by_idx
                    .get(i)
                    .cloned()
                    .or_else(|| old_map.get(&entry.name).cloned())
                    .unwrap_or_default();
                if deleted_lower.contains(&parsing.to_ascii_lowercase()) {
                    continue;
                }
                if !parsing.is_empty() {
                    new_map.insert(entry.name.clone(), parsing.clone());
                }
                new_entries.push(entry);
                new_by_idx.push(parsing);
            }

            *self.pane_entries_mut(pidx) = Arc::new(new_entries);
            if pidx == 0 {
                self.shell_parsing_names = Arc::new(new_map);
                self.shell_entry_parsing_by_index = new_by_idx;
            } else if let Some(p) = self.extra_panes.get_mut(pidx - 1) {
                p.shell_parsing_names = Arc::new(new_map);
                p.shell_entry_parsing_by_index = new_by_idx;
            }
            self.clear_pane_selection(pidx);
        }
    }

    /// Clears all entries in any open Recycle Bin pane immediately after emptying the Recycle Bin.
    pub(super) fn clear_recycle_bin_panes(&mut self) {
        let pane_count = self.pane_count();
        for pidx in 0..pane_count {
            let is_rb = matches!(
                self.pane_location(pidx),
                Some(Location::Shell { parsing_name, .. })
                    if parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder")
            );
            if !is_rb {
                continue;
            }
            *self.pane_entries_mut(pidx) = Arc::new(Vec::new());
            if pidx == 0 {
                self.shell_parsing_names = Arc::new(HashMap::new());
                self.shell_entry_parsing_by_index.clear();
            } else if let Some(p) = self.extra_panes.get_mut(pidx - 1) {
                p.shell_parsing_names = Arc::new(HashMap::new());
                p.shell_entry_parsing_by_index.clear();
            }
            self.clear_pane_selection(pidx);
        }
    }

    pub(super) fn pane_file_list(&self, pane_idx: usize) -> &FileListState {
        if pane_idx == 0 {
            &self.file_list
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or(&self.file_list, |p| &p.file_list)
        }
    }

    pub(super) fn pane_file_list_mut(&mut self, pane_idx: usize) -> &mut FileListState {
        if pane_idx == 0 {
            &mut self.file_list
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            &mut p.file_list
        } else {
            &mut self.file_list
        }
    }

    pub(super) fn pane_selection(&self, pane_idx: usize) -> Vec<usize> {
        if pane_idx == 0 {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map_or_else(Vec::new, |t| t.selection().to_vec())
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or_else(Vec::new, |p| p.tab.selection().to_vec())
        }
    }

    pub(super) fn set_pane_selection<I: IntoIterator<Item = usize>>(
        &mut self,
        pane_idx: usize,
        indices: I,
    ) {
        if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.set_selection(indices);
            }
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.tab.set_selection(indices);
        }
    }

    pub(super) fn clear_pane_selection(&mut self, pane_idx: usize) -> bool {
        if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
                .is_some_and(|tab| {
                    let non_empty = !tab.selection().is_empty();
                    tab.clear_selection();
                    non_empty
                })
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            let non_empty = !p.tab.selection().is_empty();
            p.tab.clear_selection();
            non_empty
        } else {
            false
        }
    }

    pub(super) fn pane_view_mode(&self, pane_idx: usize) -> ViewMode {
        if pane_idx == 0 {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map_or(ViewMode::Details, |t| t.view_mode)
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or(ViewMode::Details, |p| p.tab.view_mode)
        }
    }

    pub(super) fn pane_zoom_step(&self, pane_idx: usize) -> u8 {
        self.pane_file_list(pane_idx).zoom_step
    }

    pub(super) fn pane_sort(&self, pane_idx: usize) -> (SortColumn, SortDirection) {
        if pane_idx == 0 {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map_or((SortColumn::Name, SortDirection::Ascending), |t| {
                    (t.sort_column, t.sort_direction)
                })
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or((SortColumn::Name, SortDirection::Ascending), |p| {
                    (p.tab.sort_column, p.tab.sort_direction)
                })
        }
    }

    pub(super) fn pane_can_go_back(&self, pane_idx: usize) -> bool {
        if pane_idx == 0 {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .is_some_and(TabState::can_go_back)
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .is_some_and(|p| p.tab.can_go_back())
        }
    }

    pub(super) fn pane_can_go_forward(&self, pane_idx: usize) -> bool {
        if pane_idx == 0 {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .is_some_and(TabState::can_go_forward)
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .is_some_and(|p| p.tab.can_go_forward())
        }
    }

    pub(super) fn pane_is_loading(&self, pane_idx: usize) -> bool {
        if pane_idx == 0 {
            self.is_loading
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .is_some_and(|p| p.is_loading)
        }
    }

    pub(super) fn pane_load_error(&self, pane_idx: usize) -> Option<&str> {
        if pane_idx == 0 {
            self.load_error.as_deref()
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .and_then(|p| p.load_error.as_deref())
        }
    }

    pub(super) fn pane_load_error_is_access_denied(&self, pane_idx: usize) -> bool {
        if pane_idx == 0 {
            self.load_error_is_access_denied
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .is_some_and(|p| p.load_error_is_access_denied)
        }
    }

    pub(super) fn pane_scan_gen(&self, pane_idx: usize) -> Arc<AtomicU64> {
        if pane_idx == 0 {
            Arc::clone(&self.scan_gen)
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or_else(|| Arc::clone(&self.scan_gen), |p| Arc::clone(&p.scan_gen))
        }
    }

    pub(super) fn focus_pane(
        &mut self,
        pane_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        let changed = self.active_pane != pane_idx;
        self.active_pane = pane_idx;
        let focus = self.pane_file_list(pane_idx).focus_handle.clone();
        window.focus(&focus, cx);
        if changed {
            self.file_list.context_menu = None;
            self.sync_preview(cx);
            self.sync_selection_size(window, cx);
        }
        cx.notify();
    }

    pub(super) fn add_split_pane(
        &mut self,
        dest: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let default_view = self.pane_view_mode(self.active_pane);
        let (def_col, def_dir, def_group) = {
            let state = self.app_state.borrow();
            let s = state.settings();
            (
                s.default_sort_column,
                s.default_sort_direction,
                s.default_group_by,
            )
        };
        self.add_split_pane_with_opts(
            dest,
            default_view,
            def_col,
            def_dir,
            def_group,
            default_zoom_step_for_view(default_view),
            true,
            window,
            cx,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Used both for interactive split-pane creation and full Workspace pane restoration"
    )]
    pub(super) fn add_split_pane_with_opts(
        &mut self,
        dest: Location,
        view_mode: ViewMode,
        sort_column: SortColumn,
        sort_direction: SortDirection,
        group_by: GroupBy,
        zoom_step: u8,
        focus_new: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane_count() >= MAX_SPLIT_PANES {
            return;
        }
        let pane_id = self.next_pane_id;
        self.next_pane_id = self.next_pane_id.saturating_add(1);
        let rename_input = cx.new(|cx| InputState::new(window, cx).clean_on_escape());
        let rename_sub = cx.subscribe_in(
            &rename_input,
            window,
            move |this, input, event: &InputEvent, window, cx| {
                let Some(pidx) = this.pane_index_by_id(pane_id) else {
                    return;
                };
                match event {
                    InputEvent::PressEnter { .. } => {
                        this.active_pane = pidx;
                        let new_name = input.read(cx).value().to_string();
                        this.commit_inline_rename(&new_name, window, cx);
                    }
                    InputEvent::Blur => {
                        this.active_pane = pidx;
                        this.cancel_inline_rename(window, cx);
                    }
                    _ => {}
                }
            },
        );
        let mut file_list = FileListState::new(rename_input, cx.focus_handle());
        file_list.zoom_step = zoom_step;
        let tab = TabState::new_with_sort_and_group(
            TabId(pane_id),
            dest,
            view_mode,
            sort_column,
            sort_direction,
            group_by,
        );
        let pane = SplitPane {
            id: pane_id,
            tab,
            entries: Arc::new(Vec::new()),
            shell_parsing_names: Arc::new(HashMap::new()),
            shell_entry_parsing_by_index: Vec::new(),
            loaded_location: None,
            watcher: None,
            watcher_path: None,
            watcher_gen: Arc::new(AtomicU64::new(0)),
            scan_gen: Arc::new(AtomicU64::new(0)),
            is_loading: false,
            load_error: None,
            load_error_is_access_denied: false,
            pending_refresh: false,
            rescan_after_load: false,
            file_list,
            _rename_sub: rename_sub,
        };
        self.extra_panes.push(pane);
        let new_idx = self.pane_count() - 1;
        if focus_new {
            self.active_pane = new_idx;
            self.address_editing = false;
        }
        self.start_pane_directory_load(new_idx, false, window, cx);
        if focus_new {
            let focus = self.pane_file_list(new_idx).focus_handle.clone();
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    pub(super) fn close_split_pane(
        &mut self,
        pane_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane_count() <= 1 || pane_idx >= self.pane_count() {
            return;
        }
        self.file_list.context_menu = None;
        if pane_idx == 0 {
            let mut promoted = self.extra_panes.remove(0);
            if let Some(watcher) = promoted.watcher.take() {
                cx.background_executor()
                    .spawn(async move { drop(watcher) })
                    .detach();
            }
            let next_loc = promoted.tab.location().clone();
            let next_view = promoted.tab.view_mode;
            let next_sort_col = promoted.tab.sort_column;
            let next_sort_dir = promoted.tab.sort_direction;
            let next_group_by = promoted.tab.group_by;
            self.file_list.zoom_step = promoted.file_list.zoom_step;
            {
                let mut state = self.app_state.borrow_mut();
                if let Some(tab) = state
                    .window_mut(self.window_id)
                    .and_then(|w| w.active_tab_mut())
                {
                    tab.navigate(next_loc);
                    tab.view_mode = next_view;
                    tab.sort_column = next_sort_col;
                    tab.sort_direction = next_sort_dir;
                    tab.group_by = next_group_by;
                }
            }
            if self.active_pane > 0 {
                self.active_pane = self.active_pane.saturating_sub(1);
            }
            self.start_pane_directory_load(0, false, window, cx);
        } else {
            let mut removed = self.extra_panes.remove(pane_idx - 1);
            if let Some(watcher) = removed.watcher.take() {
                cx.background_executor()
                    .spawn(async move { drop(watcher) })
                    .detach();
            }
            if self.active_pane == pane_idx {
                self.active_pane = pane_idx.saturating_sub(1);
            } else if self.active_pane > pane_idx {
                self.active_pane = self.active_pane.saturating_sub(1);
            }
        }
        let focus = self.pane_file_list(self.active_pane).focus_handle.clone();
        window.focus(&focus, cx);
        self.sync_preview(cx);
        self.sync_selection_size(window, cx);
        cx.notify();
    }

    pub(super) fn start_directory_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_pane_directory_load(0, false, window, cx);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Pane directory load handles in-place scroll preservation, FS streaming, ZIP listing, and Shell streaming"
    )]
    pub(super) fn start_pane_directory_load(
        &mut self,
        pane_idx: usize,
        preserve_search: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let include_hidden = self.app_state.borrow().settings().show_hidden;
        let pane_id = self.pane_id_at(pane_idx);
        let (location, generation, sort_col, sort_dir, group_by) = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            if !preserve_search {
                tab.clear_selection();
            }
            (
                tab.location().clone(),
                tab.generation(),
                tab.sort_column,
                tab.sort_direction,
                tab.group_by,
            )
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            if !preserve_search {
                p.tab.clear_selection();
            }
            (
                p.tab.location().clone(),
                p.tab.generation(),
                p.tab.sort_column,
                p.tab.sort_direction,
                p.tab.group_by,
            )
        } else {
            return;
        };
        let sort_seed = self.sort_seed;

        let scan_gen = self.pane_scan_gen(pane_idx);
        scan_gen.store(generation, Ordering::Release);

        let is_same_location = if pane_idx == 0 {
            let same = self.loaded_location.as_ref() == Some(&location);
            self.loaded_location = Some(location.clone());
            same
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            let same = p.loaded_location.as_ref() == Some(&location);
            p.loaded_location = Some(location.clone());
            same
        } else {
            false
        };

        if !preserve_search {
            if pane_idx == self.active_pane {
                self.clear_search_state();
                self.search_input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                });
                self.file_list.context_menu = None;
            }
            let fl = self.pane_file_list_mut(pane_idx);
            fl.selection_anchor = None;
            fl.renaming_index = None;
            fl.rename_error = None;
            fl.typeahead.clear();
        }
        if !is_same_location {
            if pane_idx == 0 {
                self.entries = Arc::new(Vec::new());
                self.shell_parsing_names = Arc::new(HashMap::new());
                self.shell_entry_parsing_by_index.clear();
            } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                p.entries = Arc::new(Vec::new());
                p.shell_parsing_names = Arc::new(HashMap::new());
                p.shell_entry_parsing_by_index.clear();
            }
            let fl = self.pane_file_list_mut(pane_idx);
            fl.collapsed_groups.clear();
            fl.grouped_grid_layout.set((0, 0, 0));
            fl.scroll_handle
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.0), px(0.0)));
        }

        // Preserve the live `DirWatcher` when refreshing the exact same filesystem folder so
        // rapid external app creations never fall into a watcher tear-down/restart race window.
        let keep_existing_watcher = match &location {
            Location::Fs(p) => {
                if pane_idx == 0 {
                    self.watcher.is_some() && self.watcher_path.as_ref() == Some(p)
                } else {
                    self.extra_panes.get(pane_idx - 1).is_some_and(|pane| {
                        pane.watcher.is_some() && pane.watcher_path.as_ref() == Some(p)
                    })
                }
            }
            _ => false,
        };

        let old_watcher = if pane_idx == 0 {
            self.load_error = None;
            self.load_error_is_access_denied = false;
            self.pending_refresh = false;
            self.rescan_after_load = false;
            if keep_existing_watcher {
                None
            } else {
                self.watcher_path = None;
                self.watcher_gen.fetch_add(1, Ordering::AcqRel);
                self.watcher.take()
            }
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.load_error = None;
            p.load_error_is_access_denied = false;
            p.pending_refresh = false;
            p.rescan_after_load = false;
            if keep_existing_watcher {
                None
            } else {
                p.watcher_path = None;
                p.watcher_gen.fetch_add(1, Ordering::AcqRel);
                p.watcher.take()
            }
        } else {
            None
        };
        if let Some(watcher) = old_watcher {
            cx.background_executor()
                .spawn(async move { drop(watcher) })
                .detach();
        }
        self.render_caches.clear_failed();
        if !preserve_search && pane_idx == self.active_pane {
            self.sync_preview(cx);
            self.sync_selection_size(window, cx);
        }
        if pane_idx == self.active_pane && !self.address_editing && !preserve_search {
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
        }

        match location {
            Location::ThisPc | Location::Linux | Location::NetworkLocations => {
                if pane_idx == 0 {
                    self.shell_parsing_names = Arc::new(HashMap::new());
                    self.is_loading = false;
                } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                    p.shell_parsing_names = Arc::new(HashMap::new());
                    p.is_loading = false;
                }
                let need_refresh =
                    !matches!(location, Location::Linux) || self.sidebar.wsl_distros.is_empty();
                if need_refresh {
                    Self::spawn_sidebar_refresh(window, cx);
                }
                cx.notify();
            }
            Location::Fs(path) => {
                if pane_idx == 0 {
                    self.shell_parsing_names = Arc::new(HashMap::new());
                    self.is_loading = true;
                } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                    p.shell_parsing_names = Arc::new(HashMap::new());
                    p.is_loading = true;
                }
                let is_unc = path.to_string_lossy().starts_with(r"\\");
                if !is_unc {
                    self.services.search_coordinator.notify_visited(&path);
                }
                if !keep_existing_watcher {
                    let w_gen = self
                        .pane_watcher_gen(pane_idx)
                        .fetch_add(1, Ordering::AcqRel)
                        + 1;
                    Self::arm_pane_watcher_async(pane_id, w_gen, &path, window, cx);
                }
                self.spawn_pane_fs_stream(
                    pane_id,
                    path,
                    generation,
                    scan_gen,
                    sort_col,
                    sort_dir,
                    group_by,
                    sort_seed,
                    include_hidden,
                    is_same_location,
                    window,
                    cx,
                );
                cx.notify();
            }
            Location::ZipArchive {
                archive_path,
                inner_dir,
            } => {
                if pane_idx == 0 {
                    self.shell_parsing_names = Arc::new(HashMap::new());
                    self.is_loading = true;
                } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                    p.shell_parsing_names = Arc::new(HashMap::new());
                    p.is_loading = true;
                }
                let interner = Arc::clone(&self.interner);
                let bg_task = cx
                    .background_executor()
                    .spawn(async move { list_archive_dir(&archive_path, &inner_dir, &interner) });
                cx.spawn_in(window, async move |this, cx| {
                    let result = bg_task.await;
                    let _ = this.update(cx, |view, cx| {
                        let Some(pidx) = view.pane_index_by_id(pane_id) else {
                            return;
                        };
                        if view.pane_scan_gen(pidx).load(Ordering::Acquire) != generation {
                            return;
                        }
                        match result {
                            Ok(mut items) => {
                                sort_and_group_entries_by_key(
                                    &mut items,
                                    |e| e,
                                    sort_col,
                                    sort_dir,
                                    group_by,
                                    true,
                                    &view.interner,
                                    sort_seed,
                                    current_unix_secs(),
                                    local_utc_offset_secs(),
                                );
                                *view.pane_entries_mut(pidx) = Arc::new(items);
                            }
                            Err(err) => {
                                let denied = err.is_access_denied();
                                tracing::warn!(?err, "failed to list archive directory");
                                if pidx == 0 {
                                    view.load_error = Some(err.to_string());
                                    view.load_error_is_access_denied = denied;
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    p.load_error = Some(err.to_string());
                                    p.load_error_is_access_denied = denied;
                                }
                            }
                        }
                        if pidx == 0 {
                            view.is_loading = false;
                        } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                            p.is_loading = false;
                        }
                        if pidx == view.active_pane {
                            view.sync_preview(cx);
                        }
                        cx.notify();
                    });
                })
                .detach();
                cx.notify();
            }
            Location::Shell { parsing_name, .. } => {
                if pane_idx == 0 {
                    self.is_loading = true;
                } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                    p.is_loading = true;
                }
                self.spawn_pane_shell_stream(
                    pane_id,
                    parsing_name,
                    generation,
                    scan_gen,
                    sort_col,
                    sort_dir,
                    group_by,
                    sort_seed,
                    window,
                    cx,
                );
                cx.notify();
            }
            Location::Remote {
                scheme,
                host,
                port,
                username,
                path,
            } => {
                if pane_idx == 0 {
                    self.shell_parsing_names = Arc::new(HashMap::new());
                    self.is_loading = true;
                } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                    p.shell_parsing_names = Arc::new(HashMap::new());
                    p.is_loading = true;
                }
                let interner = Arc::clone(&self.interner);
                let (res_tx, res_rx) =
                    crossbeam_channel::bounded::<Result<Vec<FileEntry>, RemoteError>>(1);
                let host_bg = host.clone();
                let user_bg = username.clone().unwrap_or_default();
                let path_bg = path.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("explorer-remote-list-{pane_id}-{generation}"))
                    .spawn(move || {
                        let res = list_remote_dir(
                            scheme, &host_bg, port, &user_bg, None, &path_bg, &interner,
                        );
                        let _ = res_tx.send(res);
                    });

                cx.spawn_in(window, async move |this, cx| {
                    loop {
                        match res_rx.try_recv() {
                            Ok(result) => {
                                let _ = this.update_in(cx, |view, window, cx| {
                                    let Some(pidx) = view.pane_index_by_id(pane_id) else {
                                        return;
                                    };
                                    if view.pane_scan_gen(pidx).load(Ordering::Acquire)
                                        != generation
                                    {
                                        return;
                                    }
                                    match result {
                                        Ok(mut items) => {
                                            sort_and_group_entries_by_key(
                                                &mut items,
                                                |e| e,
                                                sort_col,
                                                sort_dir,
                                                group_by,
                                                true,
                                                &view.interner,
                                                sort_seed,
                                                current_unix_secs(),
                                                local_utc_offset_secs(),
                                            );
                                            *view.pane_entries_mut(pidx) = Arc::new(items);
                                        }
                                        Err(RemoteError::AuthRequired(msg)) => {
                                            if pidx == 0 {
                                                view.load_error = Some(msg.clone());
                                            } else if let Some(p) =
                                                view.extra_panes.get_mut(pidx - 1)
                                            {
                                                p.load_error = Some(msg.clone());
                                            }
                                            view.remote_user_input.update(cx, |inp, cx| {
                                                inp.set_value(
                                                    username.as_deref().unwrap_or(""),
                                                    window,
                                                    cx,
                                                );
                                            });
                                            view.remote_pass_input.update(cx, |inp, cx| {
                                                inp.set_value("", window, cx);
                                            });
                                            view.remote_modal = Some(RemoteAuthModalState {
                                                pane_idx: pidx,
                                                scheme,
                                                host: host.clone(),
                                                port,
                                                path: path.clone(),
                                                error_message: Some(msg),
                                            });
                                        }
                                        Err(RemoteError::Message(msg)) => {
                                            if pidx == 0 {
                                                view.load_error = Some(msg);
                                            } else if let Some(p) =
                                                view.extra_panes.get_mut(pidx - 1)
                                            {
                                                p.load_error = Some(msg);
                                            }
                                        }
                                    }
                                    if pidx == 0 {
                                        view.is_loading = false;
                                    } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                        p.is_loading = false;
                                    }
                                    if pidx == view.active_pane {
                                        view.sync_preview(cx);
                                    }
                                    cx.notify();
                                });
                                break;
                            }
                            Err(CrossbeamTryRecvError::Empty) => {
                                cx.background_executor()
                                    .timer(Duration::from_millis(24))
                                    .await;
                            }
                            Err(CrossbeamTryRecvError::Disconnected) => break,
                        }
                    }
                })
                .detach();
                cx.notify();
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn spawn_pane_shell_stream(
        &self,
        pane_id: u64,
        parsing_name: String,
        generation: u64,
        scan_gen: Arc<AtomicU64>,
        sort_col: SortColumn,
        sort_dir: SortDirection,
        group_by: GroupBy,
        sort_seed: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_network = parsing_name.eq_ignore_ascii_case("shell:NetworkPlacesFolder");
        let effective_group = if is_network && group_by == GroupBy::DateModified {
            GroupBy::None
        } else {
            group_by
        };
        let (batch_tx, batch_rx) = unbounded::<Vec<ShellEntry>>();
        let (err_tx, err_rx) = crossbeam_channel::bounded::<(String, bool)>(1);
        let interner = Arc::clone(&self.interner);

        let interner_bg = Arc::clone(&interner);
        let _ = std::thread::Builder::new()
            .name(format!("explorer-shell-stream-{pane_id}-{generation}"))
            .spawn(move || {
                if let Err(err) = stream_shell_namespace(
                    &parsing_name,
                    &interner_bg,
                    generation,
                    &scan_gen,
                    &batch_tx,
                ) && !matches!(err, explorer_fs::FsError::Cancelled)
                {
                    tracing::warn!(?err, %parsing_name, "failed to stream shell namespace");
                    let _ = err_tx.send((err.to_string(), err.is_access_denied()));
                }
            });

        cx.spawn_in(window, async move |this, cx| {
            let mut staged_pairs: Vec<(FileEntry, String)> = Vec::new();
            let mut staged_map: HashMap<CompactString, String> = HashMap::new();
            let mut published_initial = false;
            loop {
                let mut batches = Vec::new();
                let mut disconnected = false;
                loop {
                    match batch_rx.try_recv() {
                        Ok(batch) => batches.push(batch),
                        Err(CrossbeamTryRecvError::Empty) => break,
                        Err(CrossbeamTryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }

                if !batches.is_empty() || disconnected {
                    let mut received_any = false;
                    for batch in batches {
                        for se in batch {
                            staged_map.insert(se.file.name.clone(), se.parsing_name.clone());
                            staged_pairs.push((se.file, se.parsing_name));
                            received_any = true;
                        }
                    }

                    let stream_err = if disconnected && staged_pairs.is_empty() {
                        err_rx.try_recv().ok()
                    } else {
                        None
                    };

                    // Publish once early for fast first paint (and live updates for small Network
                    // views), then sort once cleanly on disconnect to avoid O(N^2 log N) re-sorts
                    // on large Recycle Bins.
                    let should_publish = disconnected
                        || (received_any && (!published_initial || staged_pairs.len() <= 128));
                    let snapshot = if should_publish {
                        published_initial = true;
                        let mut pairs = if disconnected {
                            std::mem::take(&mut staged_pairs)
                        } else {
                            staged_pairs.clone()
                        };
                        sort_and_group_entries_by_key(
                            &mut pairs,
                            |p| &p.0,
                            sort_col,
                            sort_dir,
                            effective_group,
                            true,
                            &interner,
                            sort_seed,
                            current_unix_secs(),
                            local_utc_offset_secs(),
                        );
                        let (files, by_idx): (Vec<FileEntry>, Vec<String>) =
                            pairs.into_iter().unzip();
                        Some((Arc::new(files), by_idx, Arc::new(staged_map.clone())))
                    } else {
                        None
                    };

                    let ok = this
                        .update(cx, |view, cx| {
                            let Some(pidx) = view.pane_index_by_id(pane_id) else {
                                return;
                            };
                            if view.pane_scan_gen(pidx).load(Ordering::Acquire) != generation {
                                return;
                            }
                            if let Some((entries, by_idx, map)) = snapshot {
                                if pidx == 0 {
                                    view.shell_parsing_names = map;
                                    view.shell_entry_parsing_by_index = by_idx;
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    p.shell_parsing_names = map;
                                    p.shell_entry_parsing_by_index = by_idx;
                                }
                                *view.pane_entries_mut(pidx) = entries;
                            }
                            if disconnected {
                                if pidx == 0 {
                                    if let Some((err, denied)) = stream_err {
                                        view.load_error = Some(err);
                                        view.load_error_is_access_denied = denied;
                                    }
                                    view.is_loading = false;
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    if let Some((err, denied)) = stream_err {
                                        p.load_error = Some(err);
                                        p.load_error_is_access_denied = denied;
                                    }
                                    p.is_loading = false;
                                }
                                if pidx == view.active_pane {
                                    view.sync_preview(cx);
                                }
                            }
                            cx.notify();
                        })
                        .is_ok();
                    if !ok || disconnected {
                        break;
                    }
                }

                cx.background_executor()
                    .timer(Duration::from_millis(24))
                    .await;
            }
        })
        .detach();
    }

    /// Arms a Win32 [`DirWatcher`] completely off the UI thread so slow UNC/network paths never
    /// stall GPUI rendering while opening the directory handle.
    ///
    /// Validated against `watcher_gen` (NOT `scan_gen`) so the watcher stays continuously alive
    /// across directory refreshes and `F5` reloads of the same folder without missing rapid external
    /// file/folder creations.
    #[expect(
        clippy::too_many_lines,
        reason = "Starts Win32 DirWatcher off-thread, validates watcher_gen, drains burst events, and schedules deferred rescans"
    )]
    fn arm_pane_watcher_async(
        pane_id: u64,
        watcher_gen: u64,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (watch_tx, watch_rx) = crossbeam_channel::bounded::<WatchEvent>(16);
        let path_owned = path.to_path_buf();
        let path_for_store = path_owned.clone();
        let bg_start = cx.background_executor().spawn(async move {
            DirWatcher::start(path_owned, Duration::from_millis(120), watch_tx)
        });

        cx.spawn_in(window, async move |this, cx| {
            let watcher = match bg_start.await {
                Ok(w) => w,
                Err(err) => {
                    tracing::debug!(?err, "DirWatcher could not watch path");
                    return;
                }
            };

            let attached = this
                .update(cx, |view, cx| {
                    let Some(pidx) = view.pane_index_by_id(pane_id) else {
                        cx.background_executor()
                            .spawn(async move { drop(watcher) })
                            .detach();
                        return false;
                    };
                    if view.pane_watcher_gen(pidx).load(Ordering::Acquire) != watcher_gen {
                        cx.background_executor()
                            .spawn(async move { drop(watcher) })
                            .detach();
                        return false;
                    }
                    let replaced = if pidx == 0 {
                        view.watcher_path = Some(path_for_store);
                        view.watcher.replace(watcher)
                    } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                        p.watcher_path = Some(path_for_store);
                        p.watcher.replace(watcher)
                    } else {
                        cx.background_executor()
                            .spawn(async move { drop(watcher) })
                            .detach();
                        return false;
                    };
                    if let Some(old) = replaced {
                        cx.background_executor()
                            .spawn(async move { drop(old) })
                            .detach();
                    }
                    true
                })
                .unwrap_or(false);

            if !attached {
                return;
            }

            loop {
                let mut got_event = false;
                let mut disconnected = false;
                loop {
                    match watch_rx.try_recv() {
                        Ok(_ev) => got_event = true,
                        Err(CrossbeamTryRecvError::Empty) => break,
                        Err(CrossbeamTryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
                if got_event {
                    let alive = this
                        .update_in(cx, |view, window, cx| {
                            let Some(pidx) = view.pane_index_by_id(pane_id) else {
                                return;
                            };
                            if view.pane_watcher_gen(pidx).load(Ordering::Acquire) != watcher_gen {
                                return;
                            }
                            if view.pane_file_list(pidx).renaming_index.is_some() {
                                if pidx == 0 {
                                    view.pending_refresh = true;
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    p.pending_refresh = true;
                                }
                                return;
                            }
                            if view.pane_is_loading(pidx) {
                                if pidx == 0 {
                                    view.rescan_after_load = true;
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    p.rescan_after_load = true;
                                }
                                return;
                            }
                            view.refresh_pane_background(pidx, window, cx);
                        })
                        .is_ok();
                    if !alive {
                        break;
                    }
                }
                if disconnected {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
            }
        })
        .detach();
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::fn_params_excessive_bools,
        clippy::too_many_lines
    )]
    fn spawn_pane_fs_stream(
        &self,
        pane_id: u64,
        path: PathBuf,
        generation: u64,
        scan_gen: Arc<AtomicU64>,
        sort_col: SortColumn,
        sort_dir: SortDirection,
        group_by: GroupBy,
        sort_seed: u64,
        include_hidden: bool,
        preserve_existing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (chunk_tx, chunk_rx) = crossbeam_channel::bounded::<DirChunk>(16);
        let (err_tx, err_rx) = crossbeam_channel::bounded::<(String, bool)>(1);
        let interner = Arc::clone(&self.interner);
        let opts = ReadOptions {
            include_hidden,
            ..ReadOptions::default()
        };

        let interner_bg = Arc::clone(&interner);
        if path.to_string_lossy().starts_with(r"\\") {
            // Run UNC / WSL (`\\wsl.localhost\...`) enumeration on a dedicated OS thread so
            // cold-booting a stopped WSL distro or contacting a slow SMB host never starves GPUI's
            // shared background executor pool.
            let _ = std::thread::Builder::new()
                .name(format!("explorer-unc-stream-{pane_id}-{generation}"))
                .spawn(move || {
                    if let Err(err) = stream_directory(
                        &path,
                        &interner_bg,
                        opts,
                        generation,
                        &scan_gen,
                        &chunk_tx,
                    ) {
                        tracing::debug!(?err, "UNC directory stream ended");
                        let _ = err_tx.send((err.to_string(), err.is_access_denied()));
                    }
                });
        } else {
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = stream_directory(
                        &path,
                        &interner_bg,
                        opts,
                        generation,
                        &scan_gen,
                        &chunk_tx,
                    ) {
                        tracing::debug!(?err, "directory stream ended");
                        let _ = err_tx.send((err.to_string(), err.is_access_denied()));
                    }
                })
                .detach();
        }

        cx.spawn_in(window, async move |this, cx| {
            let mut staged: Vec<FileEntry> = Vec::new();
            let mut published_initial = false;
            loop {
                let mut batches = Vec::new();
                let mut disconnected = false;
                loop {
                    match chunk_rx.try_recv() {
                        Ok(chunk) => batches.push(chunk),
                        Err(CrossbeamTryRecvError::Empty) => break,
                        Err(CrossbeamTryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }

                if !batches.is_empty() || disconnected {
                    let mut saw_final = false;
                    for chunk in batches {
                        if chunk.generation == generation {
                            staged.extend(chunk.entries);
                            if chunk.is_final {
                                saw_final = true;
                            }
                        }
                    }
                    let final_entries = if saw_final || disconnected {
                        let mut final_vec = std::mem::take(&mut staged);
                        sort_and_group_entries_by_key(
                            &mut final_vec,
                            |e| e,
                            sort_col,
                            sort_dir,
                            group_by,
                            true,
                            &interner,
                            sort_seed,
                            current_unix_secs(),
                            local_utc_offset_secs(),
                        );
                        Some(Arc::new(final_vec))
                    } else if !preserve_existing && !published_initial && !staged.is_empty() {
                        published_initial = true;
                        let mut initial_sorted = staged.clone();
                        sort_and_group_entries_by_key(
                            &mut initial_sorted,
                            |e| e,
                            sort_col,
                            sort_dir,
                            group_by,
                            true,
                            &interner,
                            sort_seed,
                            current_unix_secs(),
                            local_utc_offset_secs(),
                        );
                        Some(Arc::new(initial_sorted))
                    } else {
                        None
                    };
                    let stream_err = if !saw_final && disconnected {
                        err_rx.try_recv().ok()
                    } else {
                        None
                    };

                    let ok = this
                        .update_in(cx, |view, window, cx| {
                            let Some(pidx) = view.pane_index_by_id(pane_id) else {
                                return;
                            };
                            if view.pane_scan_gen(pidx).load(Ordering::Acquire) != generation {
                                return;
                            }
                            if let Some(entries) = final_entries {
                                *view.pane_entries_mut(pidx) = entries;
                            }
                            if saw_final || disconnected {
                                let should_rescan = if pidx == 0 {
                                    if let Some((err, denied)) = stream_err {
                                        view.load_error = Some(err);
                                        view.load_error_is_access_denied = denied;
                                    }
                                    view.is_loading = false;
                                    std::mem::take(&mut view.rescan_after_load)
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    if let Some((err, denied)) = stream_err {
                                        p.load_error = Some(err);
                                        p.load_error_is_access_denied = denied;
                                    }
                                    p.is_loading = false;
                                    std::mem::take(&mut p.rescan_after_load)
                                } else {
                                    false
                                };
                                if pidx == view.active_pane {
                                    view.sync_preview(cx);
                                }
                                if should_rescan {
                                    view.refresh_pane_background(pidx, window, cx);
                                }
                            }
                            cx.notify();
                        })
                        .is_ok();
                    if !ok || disconnected {
                        break;
                    }
                }

                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
            }
        })
        .detach();
    }
}
